//! The store against a real PostgreSQL. Skipped unless
//! PENATIA_TEST_DATABASE_URL names the owner of an empty database, e.g.
//!
//!   docker run -d --rm -e POSTGRES_PASSWORD=test -e POSTGRES_DB=penatia \
//!       -p 127.0.0.1:15433:5432 postgres:17
//!   PENATIA_TEST_DATABASE_URL=postgres://postgres:test@127.0.0.1:15433/penatia \
//!       cargo test -p penatia-store

use penatia_core::audit::{AuditEntry, AuditKind};
use penatia_core::grants::Scope;
use penatia_core::ingest::Sample;
use penatia_core::model::{
    Access, CapabilityId, CapabilityRef, CapabilitySchema, DeviceId, Fidelity, Lifecycle,
    Principal, Privilege, SeriesId, ValueType,
};
use penatia_core::registry::{Capability, Device, Endpoint};
use penatia_store::{DbConfig, MIGRATIONS, Pairing, Store};
use tokio::sync::Mutex as AsyncMutex;
use tokio_postgres::NoTls;

/// Serialize `Store::connect` across all tests in this binary so concurrent
/// `CREATE ROLE` / `ALTER ROLE` statements in `0001_roles_and_schemas.sql`
/// never collide on cluster-wide `pg_authid` tuples.
static CONNECT_LOCK: AsyncMutex<()> = AsyncMutex::const_new(());

async fn connect_serialized(config: &DbConfig) -> (Store, Vec<&'static str>) {
    let _guard = CONNECT_LOCK.lock().await;
    for attempt in 0..8 {
        match Store::connect(config).await {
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

fn device() -> Device {
    let capability = |series, id, writable, fidelity, unit: &str| Capability {
        series: SeriesId(series),
        schema: CapabilitySchema {
            id,
            value_type: ValueType::Float,
            access: Access {
                readable: true,
                writable,
                reportable: true,
                nullable: false,
            },
            unit: Some(unit.to_owned()),
            min: Some(10.0),
            max: Some(32.0),
            fidelity,
        },
    };
    Device {
        id: DeviceId(7),
        plugin: "test-plugin".to_owned(),
        key: "remote".to_owned(),
        name: "Remote".to_owned(),
        vendor: None,
        model: Some("ARC466A41".to_owned()),
        lifecycle: Lifecycle::Ready,
        endpoints: vec![Endpoint {
            number: 1,
            device_type: Some(0x0301),
            label: "Air conditioner".to_owned(),
            capabilities: vec![
                capability(
                    21,
                    CapabilityId::matter(0x0201, 0x0011),
                    true,
                    Fidelity::Assumed,
                    "°C",
                ),
                capability(
                    22,
                    CapabilityId::extension("x.daikin.econo").unwrap(),
                    true,
                    Fidelity::Assumed,
                    "",
                ),
            ],
        }],
    }
}

#[tokio::test]
async fn the_store_round_trips_everything_it_persists() {
    let Ok(owner_url) = std::env::var("PENATIA_TEST_DATABASE_URL") else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let config = DbConfig {
        owner_url: owner_url.clone(),
        app_password: "app' password".to_owned(),
        telemetry_password: "telemetry-password".to_owned(),
    };

    // Migrations apply once; a second start applies nothing.
    let (_, applied) = connect_serialized(&config).await;
    assert_eq!(applied.len(), MIGRATIONS.len());
    let (store, applied) = connect_serialized(&config).await;
    assert!(applied.is_empty());

    // Registry: the device comes back identical, ids included.
    store
        .upsert_plugin("test-plugin", "0.1.0", &"ab".repeat(32), r#"{"plugin":{}}"#)
        .await
        .unwrap();
    store
        .set_plugin_state("test-plugin", "running")
        .await
        .unwrap();
    let saved = device();
    store.save_device(&saved).await.unwrap();
    store.save_device(&saved).await.unwrap();
    assert_eq!(store.load_devices().await.unwrap(), vec![saved]);

    // Principals and grants.
    let owner = store
        .ensure_principal("user", "owner", &[1; 32])
        .await
        .unwrap();
    let again = store
        .ensure_principal("user", "owner", &[2; 32])
        .await
        .unwrap();
    assert_eq!(owner, again);
    store
        .ensure_grant_on_all(owner, Privilege::Admin)
        .await
        .unwrap();
    store
        .ensure_grant_on_all(owner, Privilege::Admin)
        .await
        .unwrap();
    let principals = store.principals().await.unwrap();
    assert_eq!(principals.len(), 1);
    assert_eq!(principals[0].principal, Principal::User(owner));
    assert_eq!(principals[0].token_sha256, [2; 32]);
    let grants = store.load_grants().await.unwrap();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0].scope, Scope::All);
    assert_eq!(grants[0].privilege, Privilege::Admin);

    // Audit: sequence numbers from the database, read back in order.
    let entry = |kind, command| AuditEntry {
        at: 1_800_000_000_123,
        principal: Principal::User(owner),
        kind,
        target: CapabilityRef {
            device: DeviceId(7),
            endpoint: 1,
            capability: CapabilityId::matter(0x0201, 0x0011),
        },
        command,
        detail: "set Float(25.5)".to_owned(),
    };
    let requested = entry(AuditKind::ActionRequested, None);
    let first = store.append_audit(&requested).await.unwrap();
    let succeeded = entry(AuditKind::ActionSucceeded, Some(first));
    let second = store.append_audit(&succeeded).await.unwrap();
    assert_eq!(second, first + 1);
    let recent = store.recent_audit(10).await.unwrap();
    assert_eq!(recent.len(), 2);
    assert_eq!((recent[0].seq, &recent[0].entry), (first, &requested));
    assert_eq!((recent[1].seq, &recent[1].entry), (second, &succeeded));

    // Plugin kv.
    assert_eq!(store.kv_get("test-plugin", "k").await.unwrap(), None);
    store.kv_set("test-plugin", "k", b"one").await.unwrap();
    store.kv_set("test-plugin", "k", b"two").await.unwrap();
    let stored = store.kv_get("test-plugin", "k").await.unwrap();
    assert_eq!(stored.as_deref(), Some(&b"two"[..]));
    store.kv_delete("test-plugin", "k").await.unwrap();
    assert_eq!(store.kv_get("test-plugin", "k").await.unwrap(), None);

    // Telemetry: today's sample lands in today's partition, not the default.
    assert_eq!(store.ensure_partitions().await.unwrap().len(), 2);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let sample = Sample {
        at: i64::try_from(now).unwrap(),
        device: DeviceId(7),
        series: SeriesId(21),
        value: 25.5,
    };
    assert_eq!(store.write_samples(&[sample]).await.unwrap(), 1);
    assert_eq!(store.write_samples(&[]).await.unwrap(), 0);

    // Reading back, downsampled: 60 readings a second apart in the last
    // minute, read as 6 buckets of 10 s. Each bucket averages its own ten.
    let start = sample.at - 120_000;
    let minute: Vec<Sample> = (0..60)
        .map(|i| Sample {
            at: start + i * 1_000,
            device: DeviceId(7),
            series: SeriesId(22),
            value: f64::from(i32::try_from(i).unwrap()),
        })
        .collect();
    store.write_samples(&minute).await.unwrap();
    let read = store
        .read_series(
            DeviceId(7),
            &[SeriesId(21), SeriesId(22)],
            start,
            start + 60_000,
            6,
        )
        .await
        .unwrap();
    // Series 21 has nothing in that minute, so only series 22 comes back.
    assert_eq!(read.len(), 1);
    let (series, buckets) = &read[0];
    assert_eq!(*series, SeriesId(22));
    assert_eq!(buckets.len(), 6);
    for (i, bucket) in buckets.iter().enumerate() {
        let first = f64::from(u32::try_from(i).unwrap()) * 10.0;
        assert_eq!(bucket.index as usize, i);
        assert_eq!(bucket.samples, 10);
        assert!((bucket.min - first).abs() < 1e-9);
        assert!((bucket.max - (first + 9.0)).abs() < 1e-9);
        assert!((bucket.avg - (first + 4.5)).abs() < 1e-9);
    }
    // A range with no readings is empty, not an error; so is a wrong device.
    let empty = store
        .read_series(DeviceId(7), &[SeriesId(22)], start - 60_000, start, 6)
        .await
        .unwrap();
    assert!(empty.is_empty());
    let other = store
        .read_series(DeviceId(8), &[SeriesId(22)], start, start + 60_000, 6)
        .await
        .unwrap();
    assert!(other.is_empty());

    let (owner_client, connection) = tokio_postgres::connect(&owner_url, NoTls).await.unwrap();
    tokio::spawn(connection);
    let row = owner_client
        .query_one(
            "SELECT tableoid::regclass::text, value FROM telemetry.telemetry
             WHERE metric_id = 21",
            &[],
        )
        .await
        .unwrap();
    let partition: String = row.get(0);
    assert!(
        partition.starts_with("telemetry.telemetry_2"),
        "{partition}"
    );
    assert!((row.get::<_, f64>(1) - 25.5).abs() < f64::EPSILON);

    // The audit log cannot be rewritten, even by the owner.
    let rewrite = owner_client
        .execute("UPDATE app.audit SET detail = 'nothing happened'", &[])
        .await;
    assert!(rewrite.is_err());
    // And the app role cannot write telemetry (DR-0009).
    let (app_client, connection) = tokio_postgres::connect(&owner_url, NoTls).await.unwrap();
    tokio::spawn(connection);
    app_client
        .batch_execute("SET ROLE penatia_app")
        .await
        .unwrap();
    let forbidden = app_client
        .execute(
            "INSERT INTO telemetry.telemetry VALUES (now(), 1, 1, 1.0)",
            &[],
        )
        .await;
    assert!(forbidden.is_err());

    // A late declaration cannot reactivate the instance.
    let pairing = Pairing {
        enrollment: "1".repeat(32),
        instance: "test-plugin".into(),
        name: "Study".into(),
        credential: Some("2".repeat(64)),
        delivery: Some("signed payload".into()),
        release: None,
    };
    store.approve(&pairing).await.unwrap();
    assert_eq!(
        store.pairings().await.unwrap()[0].credential,
        pairing.credential
    );
    let release = "3".repeat(64);
    store
        .retire(&pairing, &release, &Principal::User(owner))
        .await
        .unwrap();
    assert!(store.approve(&pairing).await.is_err());
    let retired = store.pairings().await.unwrap().pop().unwrap();
    assert!(retired.credential.is_none() && retired.delivery.is_none());
    assert_eq!(retired.release, Some(release));
    store.save_device(&device()).await.unwrap();
    assert_eq!(
        store.load_devices().await.unwrap()[0].lifecycle,
        Lifecycle::Removed
    );
}

mod gpu_isolated {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    const APP_PASSWORD: &str = "app' password";
    const TELEMETRY_PASSWORD: &str = "telemetry-password";
    static DB_SEQ: AtomicU64 = AtomicU64::new(1);

    pub(super) struct IsolatedDb {
        admin_url: String,
        db_name: String,
        owner_url: String,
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

    impl IsolatedDb {
        pub(super) async fn create(tag: &str) -> Option<Self> {
            let base_url = std::env::var("PENATIA_TEST_DATABASE_URL").ok()?;
            let seq = DB_SEQ.fetch_add(1, Ordering::Relaxed);
            let db_name = format!("penatia_gpu_{tag}_{}_{seq}", std::process::id());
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

        pub(super) async fn connect_store(&self) -> (Store, Vec<&'static str>) {
            let config = DbConfig {
                owner_url: self.owner_url.clone(),
                app_password: APP_PASSWORD.to_owned(),
                telemetry_password: TELEMETRY_PASSWORD.to_owned(),
            };
            connect_serialized(&config).await
        }

        pub(super) async fn drop_db(self) {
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
}

#[tokio::test]
async fn dynamic_gpu_series_survive_reload_with_the_same_ids() {
    let Some(db) = gpu_isolated::IsolatedDb::create("reload").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let (store, _) = db.connect_store().await;
    store
        .upsert_plugin(
            "dev.conol.host@gpu",
            "0.1.0",
            &"cd".repeat(32),
            r#"{"plugin":{}}"#,
        )
        .await
        .unwrap();

    let nullable_read = Access {
        readable: true,
        writable: false,
        reportable: true,
        nullable: true,
    };
    let mut dev = Device {
        id: DeviceId(77),
        plugin: "dev.conol.host@gpu".to_owned(),
        key: "host".to_owned(),
        name: "GPU Box".to_owned(),
        vendor: None,
        model: Some("Penatia Agent".to_owned()),
        lifecycle: Lifecycle::Ready,
        endpoints: vec![Endpoint {
            number: 1,
            device_type: None,
            label: "Processor".to_owned(),
            capabilities: vec![
                Capability {
                    series: SeriesId(701),
                    schema: CapabilitySchema {
                        id: CapabilityId::extension("x.host.gpu-scan").unwrap(),
                        value_type: ValueType::Text,
                        access: nullable_read,
                        unit: None,
                        min: None,
                        max: None,
                        fidelity: Fidelity::Reported,
                    },
                },
                Capability {
                    series: SeriesId(702),
                    schema: CapabilitySchema {
                        id: CapabilityId::extension("x.host.gpu-3f9c0a17b2e4-info").unwrap(),
                        value_type: ValueType::Text,
                        access: nullable_read,
                        unit: None,
                        min: None,
                        max: None,
                        fidelity: Fidelity::Reported,
                    },
                },
                Capability {
                    series: SeriesId(703),
                    schema: CapabilitySchema {
                        id: CapabilityId::extension("x.host.gpu-3f9c0a17b2e4-utilization").unwrap(),
                        value_type: ValueType::Float,
                        access: nullable_read,
                        unit: Some("%".to_owned()),
                        min: Some(0.0),
                        max: Some(100.0),
                        fidelity: Fidelity::Reported,
                    },
                },
            ],
        }],
    };
    store.save_device(&dev).await.unwrap();
    // Simulate a second dynamic capability added later on endpoint 1.
    dev.endpoints[0].capabilities.push(Capability {
        series: SeriesId(704),
        schema: CapabilitySchema {
            id: CapabilityId::extension("x.host.gpu-3f9c0a17b2e4-temperature").unwrap(),
            value_type: ValueType::Float,
            access: nullable_read,
            unit: Some("°C".to_owned()),
            min: Some(-50.0),
            max: Some(200.0),
            fidelity: Fidelity::Reported,
        },
    });
    store.save_device(&dev).await.unwrap();
    let loaded = store
        .load_devices()
        .await
        .unwrap()
        .into_iter()
        .find(|d| d.id == DeviceId(77))
        .expect("saved GPU device");
    assert_eq!(loaded, dev);
    drop(store);
    db.drop_db().await;
}

#[tokio::test]
async fn gpu_history_has_rows_for_numbers_and_none_for_text_or_null() {
    use penatia_core::Core;
    use penatia_core::model::Value;
    use penatia_core::registry::{DeviceSpec, EndpointSpec};

    let Some(db) = gpu_isolated::IsolatedDb::create("history").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let (store, _) = db.connect_store().await;
    store.ensure_partitions().await.unwrap();

    let nullable_read = Access::READ.nullable();
    let mut core = Core::in_memory();
    let dev_id = core
        .declare(DeviceSpec {
            plugin: "dev.conol.host@gpu2".into(),
            key: "host".into(),
            name: "GPU Box 2".into(),
            vendor: None,
            model: None,
            endpoints: vec![EndpointSpec {
                number: 1,
                device_type: None,
                label: "Processor".into(),
                capabilities: vec![
                    CapabilitySchema {
                        id: CapabilityId::extension("x.host.gpu-scan").unwrap(),
                        value_type: ValueType::Text,
                        access: nullable_read,
                        unit: None,
                        min: None,
                        max: None,
                        fidelity: Fidelity::Reported,
                    },
                    CapabilitySchema {
                        id: CapabilityId::extension("x.host.gpu-3f9c0a17b2e4-info").unwrap(),
                        value_type: ValueType::Text,
                        access: nullable_read,
                        unit: None,
                        min: None,
                        max: None,
                        fidelity: Fidelity::Reported,
                    },
                    CapabilitySchema {
                        id: CapabilityId::extension("x.host.gpu-3f9c0a17b2e4-utilization").unwrap(),
                        value_type: ValueType::Float,
                        access: nullable_read,
                        unit: Some("%".into()),
                        min: Some(0.0),
                        max: Some(100.0),
                        fidelity: Fidelity::Reported,
                    },
                    CapabilitySchema {
                        id: CapabilityId::extension("x.host.gpu-3f9c0a17b2e4-power").unwrap(),
                        value_type: ValueType::Float,
                        access: nullable_read,
                        unit: Some("W".into()),
                        min: Some(0.0),
                        max: None,
                        fidelity: Fidelity::Reported,
                    },
                ],
            }],
        })
        .unwrap();
    core.adopt(dev_id).unwrap();

    let now = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    let scan = CapabilityId::extension("x.host.gpu-scan").unwrap();
    let info = CapabilityId::extension("x.host.gpu-3f9c0a17b2e4-info").unwrap();
    let util = CapabilityId::extension("x.host.gpu-3f9c0a17b2e4-utilization").unwrap();
    let power = CapabilityId::extension("x.host.gpu-3f9c0a17b2e4-power").unwrap();

    core.ingest(
        "dev.conol.host@gpu2",
        "host",
        1,
        &scan,
        Value::Text(r#"{"v":1,"n":1,"more":0}"#.into()),
        now,
    )
    .unwrap();
    core.ingest(
        "dev.conol.host@gpu2",
        "host",
        1,
        &info,
        Value::Text(r#"{"v":1,"model":"Mali-G52"}"#.into()),
        now,
    )
    .unwrap();
    core.ingest(
        "dev.conol.host@gpu2",
        "host",
        1,
        &util,
        Value::Float(42.0),
        now,
    )
    .unwrap();
    core.ingest("dev.conol.host@gpu2", "host", 1, &power, Value::Null, now)
        .unwrap();

    let rows = core.telemetry_mut().drain(100);
    assert_eq!(
        rows.len(),
        1,
        "only numeric non-null reading produces a row"
    );
    assert_eq!(store.write_samples(&rows).await.unwrap(), 1);

    let util_series = core
        .registry()
        .capability(&CapabilityRef {
            device: dev_id,
            endpoint: 1,
            capability: util,
        })
        .unwrap()
        .series;
    let power_series = core
        .registry()
        .capability(&CapabilityRef {
            device: dev_id,
            endpoint: 1,
            capability: power,
        })
        .unwrap()
        .series;
    let read = store
        .read_series(
            dev_id,
            &[util_series, power_series],
            now - 10_000,
            now + 10_000,
            2,
        )
        .await
        .unwrap();
    assert_eq!(read.len(), 1);
    assert_eq!(read[0].0, util_series);
    drop(store);
    db.drop_db().await;
}

fn drive_schemas(drive_id: &str) -> Vec<CapabilitySchema> {
    let spec = [
        ("info", ValueType::Text, None, None, None),
        ("health", ValueType::Bool, None, None, None),
        (
            "temperature",
            ValueType::Float,
            Some("°C"),
            Some(-40.0),
            Some(150.0),
        ),
        ("wear", ValueType::Int, Some("%"), Some(0.0), Some(255.0)),
        ("reallocated", ValueType::Int, None, Some(0.0), None),
        ("pending", ValueType::Int, None, Some(0.0), None),
        ("uncorrectable", ValueType::Int, None, Some(0.0), None),
        ("media-errors", ValueType::Int, None, Some(0.0), None),
        (
            "critical-warning",
            ValueType::Int,
            None,
            Some(0.0),
            Some(255.0),
        ),
        ("power-on-hours", ValueType::Int, Some("h"), Some(0.0), None),
        ("written", ValueType::Float, Some("B"), Some(0.0), None),
    ];
    spec.into_iter()
        .map(|(suffix, value_type, unit, min, max)| CapabilitySchema {
            id: CapabilityId::extension(&format!("x.host.drive-{drive_id}-{suffix}")).unwrap(),
            value_type,
            access: Access {
                readable: true,
                writable: false,
                reportable: true,
                nullable: true,
            },
            unit: unit.map(str::to_owned),
            min,
            max,
            fidelity: Fidelity::Reported,
        })
        .collect()
}

fn host_spec(plugin: &str, ep4_extra: Vec<CapabilitySchema>) -> penatia_core::registry::DeviceSpec {
    use penatia_core::registry::{DeviceSpec, EndpointSpec};
    let ro = |id: &str, value_type, unit: Option<&str>| CapabilitySchema {
        id: CapabilityId::extension(id).unwrap(),
        value_type,
        access: Access {
            readable: true,
            writable: false,
            reportable: true,
            nullable: true,
        },
        unit: unit.map(str::to_owned),
        min: None,
        max: None,
        fidelity: Fidelity::Reported,
    };
    let mut ep4 = vec![
        ro("x.host.disk-free", ValueType::Float, Some("B")),
        ro("x.host.disk-used", ValueType::Float, Some("B")),
        ro("x.host.disk-total", ValueType::Float, Some("B")),
        ro("x.host.drive-scan", ValueType::Text, None),
    ];
    ep4.extend(ep4_extra);
    // Include representative existing host + Conol endpoints (~56 capabilities) for realistic save timing.
    let mut ep5 = vec![ro("x.host.agents", ValueType::Int, None)];
    for k in [
        "claude",
        "codex",
        "cursor-agent",
        "grok",
        "opencode",
        "agy",
        "gemini",
        "aider",
    ] {
        ep5.push(ro(&format!("x.host.agents-{k}"), ValueType::Int, None));
    }
    for c in [
        "working",
        "waiting",
        "idle",
        "working-claude",
        "working-codex",
        "working-cursor",
        "working-opencode",
        "working-agy",
        "working-other",
    ] {
        ep5.push(ro(&format!("x.conol.{c}"), ValueType::Int, None));
    }
    for i in 0..3 {
        for f in ["working", "waiting", "idle"] {
            ep5.push(ro(&format!("x.conol.env{i}-{f}"), ValueType::Int, None));
        }
        for f in ["role", "state", "by-agent"] {
            ep5.push(ro(&format!("x.conol.env{i}-{f}"), ValueType::Text, None));
        }
    }
    DeviceSpec {
        plugin: plugin.to_owned(),
        key: "host".to_owned(),
        name: "Computer".to_owned(),
        vendor: None,
        model: Some("Penatia Agent".to_owned()),
        endpoints: vec![
            EndpointSpec {
                number: 1,
                device_type: None,
                label: "Processor".to_owned(),
                capabilities: vec![
                    ro("x.host.cpu-percent", ValueType::Float, Some("%")),
                    ro("x.host.load-1", ValueType::Float, None),
                    ro("x.host.load-5", ValueType::Float, None),
                    ro("x.host.load-15", ValueType::Float, None),
                    ro("x.host.cpu-count", ValueType::Int, None),
                    ro("x.host.cpu-model", ValueType::Text, None),
                    ro("x.host.os-version", ValueType::Text, None),
                ],
            },
            EndpointSpec {
                number: 2,
                device_type: None,
                label: "Memory and swap".to_owned(),
                capabilities: vec![
                    ro("x.host.memory-percent", ValueType::Float, Some("%")),
                    ro("x.host.memory-used", ValueType::Float, Some("B")),
                    ro("x.host.memory-total", ValueType::Float, Some("B")),
                    ro("x.host.swap-used", ValueType::Float, Some("B")),
                    ro("x.host.swap-total", ValueType::Float, Some("B")),
                ],
            },
            EndpointSpec {
                number: 3,
                device_type: None,
                label: "Network and disk I/O".to_owned(),
                capabilities: vec![
                    ro("x.host.network-rx", ValueType::Float, Some("B/s")),
                    ro("x.host.network-tx", ValueType::Float, Some("B/s")),
                    ro("x.host.disk-read", ValueType::Float, Some("B/s")),
                    ro("x.host.disk-write", ValueType::Float, Some("B/s")),
                ],
            },
            EndpointSpec {
                number: 4,
                device_type: None,
                label: "Root volume · /".to_owned(),
                capabilities: ep4,
            },
            EndpointSpec {
                number: 5,
                device_type: None,
                label: "Coding agent processes".to_owned(),
                capabilities: ep5,
            },
        ],
    }
}

static DRIVE_DB_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn replace_db_name(url: &str, new_db: &str) -> String {
    let (base, query) = match url.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (url, None),
    };
    let (prefix, _) = base
        .rsplit_once('/')
        .expect("database URL must include database name");
    match query {
        Some(q) => format!("{prefix}/{new_db}?{q}"),
        None => format!("{prefix}/{new_db}"),
    }
}

struct IsolatedDb {
    admin_url: String,
    db_name: String,
    owner_url: String,
}

impl IsolatedDb {
    async fn create(tag: &str) -> Option<Self> {
        let base_url = std::env::var("PENATIA_TEST_DATABASE_URL").ok()?;
        let seq = DRIVE_DB_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let db_name = format!("penatia_drv_{tag}_{}_{seq}", std::process::id());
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

    async fn connect_store(&self) -> Store {
        let config = DbConfig {
            owner_url: self.owner_url.clone(),
            app_password: "app' password".to_owned(),
            telemetry_password: "telemetry-password".to_owned(),
        };
        connect_serialized(&config).await.0
    }

    async fn drop_db(self) {
        let (client, conn) = tokio_postgres::connect(&self.admin_url, NoTls)
            .await
            .expect("connect to admin DB for cleanup");
        tokio::spawn(conn);
        // Execute DROP DATABASE WITH (FORCE) as a standalone statement (never inside a
        // multi-statement simple query transaction block) and surface any failure.
        client
            .execute(
                &format!("DROP DATABASE IF EXISTS \"{}\" WITH (FORCE)", self.db_name),
                &[],
            )
            .await
            .expect("drop isolated test database");
    }
}

#[tokio::test]
async fn dynamic_drive_series_survive_reload_with_the_same_ids() {
    let Some(db) = IsolatedDb::create("reload").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let store = db.connect_store().await;
    let plugin = "dev.conol.host@reload";
    store
        .upsert_plugin(plugin, "0.1.0", &"11".repeat(32), r#"{"plugin":{}}"#)
        .await
        .unwrap();

    let mut core = penatia_core::Core::in_memory();
    let id = core.declare(host_spec(plugin, vec![])).unwrap();
    core.adopt(id).unwrap();
    // Dynamically extend endpoint 4 with drive capabilities via registry discovery.
    let ext_id = core
        .declare(host_spec(plugin, drive_schemas("76d4f8102b90")))
        .unwrap();
    assert_eq!(ext_id, id);
    let dev = core.registry().device(id).unwrap().clone();
    store.save_device(&dev).await.unwrap();

    let loaded = store.load_devices().await.unwrap();

    // Restore into a fresh Core and verify re-declaring keeps identical SeriesIds.
    let mut restored = penatia_core::Core::in_memory();
    restored.restore_device(loaded[0].clone()).unwrap();
    restored
        .declare(host_spec(plugin, drive_schemas("76d4f8102b90")))
        .unwrap();

    drop(store);
    db.drop_db().await;

    assert_eq!(loaded, vec![dev.clone()]);
    assert_eq!(restored.registry().device(id).unwrap(), &dev);
}

#[tokio::test]
async fn drive_history_has_one_row_per_numeric_reading_and_none_for_text_or_null() {
    use penatia_core::model::Value as CoreValue;
    let Some(db) = IsolatedDb::create("history").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let store = db.connect_store().await;
    let plugin = "dev.conol.host@history";
    store
        .upsert_plugin(plugin, "0.1.0", &"22".repeat(32), r#"{"plugin":{}}"#)
        .await
        .unwrap();

    let mut core = penatia_core::Core::in_memory();
    let dev_id = core
        .declare(host_spec(plugin, drive_schemas("aaaaaaaaaaaa")))
        .unwrap();
    core.adopt(dev_id).unwrap();
    let dev = core.registry().device(dev_id).unwrap().clone();
    store.save_device(&dev).await.unwrap();
    store.ensure_partitions().await.unwrap();

    let now = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();

    // Observe through Core: Text, Bool, Float, Int, and Null.
    let obs = [
        (
            "info",
            CoreValue::Text(r#"{"v":1,"node":"nvme0n1"}"#.into()),
        ),
        ("health", CoreValue::Bool(true)),
        ("temperature", CoreValue::Float(42.5)),
        ("wear", CoreValue::Int(7)),
        ("reallocated", CoreValue::Null),
    ];
    for (suffix, val) in obs {
        let cap_id =
            CapabilityId::extension(&format!("x.host.drive-aaaaaaaaaaaa-{suffix}")).unwrap();
        core.ingest(plugin, "host", 4, &cap_id, val, now).unwrap();
    }
    let samples = core.telemetry_mut().drain(100);
    let sample_count = samples.len();
    let written = store.write_samples(&samples).await.unwrap();

    let ep4 = dev.endpoints.iter().find(|e| e.number == 4).unwrap();
    let series_of = |suffix: &str| {
        ep4.capabilities
            .iter()
            .find(|c| {
                c.schema.id
                    == CapabilityId::extension(&format!("x.host.drive-aaaaaaaaaaaa-{suffix}"))
                        .unwrap()
            })
            .unwrap()
            .series
    };
    let rows = store
        .read_series(
            dev_id,
            &[
                series_of("info"),
                series_of("health"),
                series_of("temperature"),
                series_of("wear"),
                series_of("reallocated"),
            ],
            now - 60_000,
            now + 60_000,
            6,
        )
        .await
        .unwrap();

    drop(store);
    db.drop_db().await;

    // Exactly 3 numeric readings (health bool -> 1.0, temperature -> 42.5, wear -> 7.0);
    // zero for text (`info`) and null (`reallocated`).
    assert_eq!(sample_count, 3);
    assert_eq!(written, 3);
    assert_eq!(rows.len(), 3);
    for (s, buckets) in &rows {
        assert_ne!(*s, series_of("info"));
        assert_ne!(*s, series_of("reallocated"));
        assert_eq!(buckets.len(), 1);
        assert_eq!(buckets[0].samples, 1);
    }
}

#[tokio::test]
async fn replacement_drive_gets_independent_series() {
    use penatia_core::model::Value as CoreValue;
    let Some(db) = IsolatedDb::create("replace").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let store = db.connect_store().await;
    let plugin = "dev.conol.host@replace";
    store
        .upsert_plugin(plugin, "0.1.0", &"33".repeat(32), r#"{"plugin":{}}"#)
        .await
        .unwrap();
    store.ensure_partitions().await.unwrap();

    // Registry allocates series dynamically for drive 1, then replacement drive 2.
    let mut core = penatia_core::Core::in_memory();
    let dev_id = core
        .declare(host_spec(plugin, drive_schemas("111111111111")))
        .unwrap();
    core.adopt(dev_id).unwrap();
    store
        .save_device(core.registry().device(dev_id).unwrap())
        .await
        .unwrap();

    let now = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    let cap1 = CapabilityId::extension("x.host.drive-111111111111-temperature").unwrap();
    core.ingest(
        plugin,
        "host",
        4,
        &cap1,
        CoreValue::Float(41.0),
        now - 5_000,
    )
    .unwrap();
    let samples1 = core.telemetry_mut().drain(100);
    assert_eq!(store.write_samples(&samples1).await.unwrap(), 1);

    let id_after = core
        .declare(host_spec(plugin, drive_schemas("222222222222")))
        .unwrap();
    assert_eq!(id_after, dev_id);
    store
        .save_device(core.registry().device(dev_id).unwrap())
        .await
        .unwrap();

    let cap2 = CapabilityId::extension("x.host.drive-222222222222-temperature").unwrap();
    core.ingest(plugin, "host", 4, &cap2, CoreValue::Float(37.0), now)
        .unwrap();
    let samples2 = core.telemetry_mut().drain(100);
    assert_eq!(store.write_samples(&samples2).await.unwrap(), 1);

    let loaded = store.load_devices().await.unwrap().pop().unwrap();
    let ep4 = loaded.endpoints.iter().find(|e| e.number == 4).unwrap();
    let old_temp = ep4
        .capabilities
        .iter()
        .find(|c| c.schema.id == cap1)
        .unwrap();
    let new_temp = ep4
        .capabilities
        .iter()
        .find(|c| c.schema.id == cap2)
        .unwrap();
    let old_series = old_temp.series;
    let new_series = new_temp.series;
    let read_old = store
        .read_series(dev_id, &[old_series], now - 60_000, now + 60_000, 6)
        .await
        .unwrap();
    let read_new = store
        .read_series(dev_id, &[new_series], now - 60_000, now + 60_000, 6)
        .await
        .unwrap();

    drop(store);
    db.drop_db().await;

    assert_ne!(old_series, new_series);
    assert_eq!(read_old.len(), 1);
    assert_eq!(read_old[0].0, old_series);
    assert!((read_old[0].1[0].avg - 41.0).abs() < 1e-9);
    assert_eq!(read_new.len(), 1);
    assert_eq!(read_new[0].0, new_series);
    assert!((read_new[0].1[0].avg - 37.0).abs() < 1e-9);
}

#[tokio::test]
async fn saving_sixteen_drives_stays_under_budget() {
    let Some(db) = IsolatedDb::create("sixteen").await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let store = db.connect_store().await;
    let plugin = "dev.conol.host@sixteen";
    store
        .upsert_plugin(plugin, "0.1.0", &"44".repeat(32), r#"{"plugin":{}}"#)
        .await
        .unwrap();

    let mut core = penatia_core::Core::in_memory();
    let mut extra = Vec::new();
    for i in 0..16u8 {
        extra.extend(drive_schemas(&format!("{i:012x}")));
    }
    let dev_id = core.declare(host_spec(plugin, extra)).unwrap();
    core.adopt(dev_id).unwrap();
    let dev = core.registry().device(dev_id).unwrap().clone();
    // Warm connection pool once, then measure the 16-drive + full host save against the 250 ms budget.
    store.save_device(&dev).await.unwrap();
    let started = std::time::Instant::now();
    store.save_device(&dev).await.unwrap();
    let elapsed = started.elapsed();

    // Always clean up the temporary database before asserting timing!
    drop(store);
    db.drop_db().await;

    assert!(
        elapsed < std::time::Duration::from_millis(250),
        "saving host + 16 drives took {elapsed:?} (budget 250 ms)"
    );
}
