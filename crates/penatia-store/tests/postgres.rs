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
use tokio_postgres::NoTls;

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
    let (_, applied) = Store::connect(&config).await.unwrap();
    assert_eq!(applied.len(), MIGRATIONS.len());
    let (store, applied) = Store::connect(&config).await.unwrap();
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

fn drive_caps(drive_id: &str, base_series: i64) -> Vec<Capability> {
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
        .enumerate()
        .map(|(i, (suffix, value_type, unit, min, max))| Capability {
            series: SeriesId(base_series + i as i64),
            schema: CapabilitySchema {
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
            },
        })
        .collect()
}

fn host_device_with_drives(device_id: i64, plugin: &str, caps: Vec<Capability>) -> Device {
    Device {
        id: DeviceId(device_id),
        plugin: plugin.to_owned(),
        key: "host".to_owned(),
        name: "Computer".to_owned(),
        vendor: None,
        model: Some("Penatia Agent".to_owned()),
        lifecycle: Lifecycle::Ready,
        endpoints: vec![Endpoint {
            number: 4,
            device_type: None,
            label: "Root volume · /".to_owned(),
            capabilities: caps,
        }],
    }
}

async fn connect_test_store() -> Option<Store> {
    let owner_url = std::env::var("PENATIA_TEST_DATABASE_URL").ok()?;
    let config = DbConfig {
        owner_url,
        app_password: "app' password".to_owned(),
        telemetry_password: "telemetry-password".to_owned(),
    };
    let (store, _) = Store::connect(&config).await.unwrap();
    Some(store)
}

#[tokio::test]
async fn dynamic_drive_series_survive_reload_with_the_same_ids() {
    let Some(store) = connect_test_store().await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let plugin = "drive-test-reload";
    store
        .upsert_plugin(plugin, "0.1.0", &"11".repeat(32), r#"{"plugin":{}}"#)
        .await
        .unwrap();
    let dev = host_device_with_drives(101, plugin, drive_caps("76d4f8102b90", 1100));
    store.save_device(&dev).await.unwrap();
    let loaded = store
        .load_devices()
        .await
        .unwrap()
        .into_iter()
        .find(|d| d.id == DeviceId(101))
        .unwrap();
    assert_eq!(loaded, dev);
}

#[tokio::test]
async fn drive_history_has_one_row_per_numeric_reading_and_none_for_text_or_null() {
    let Some(store) = connect_test_store().await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let plugin = "drive-test-history";
    store
        .upsert_plugin(plugin, "0.1.0", &"22".repeat(32), r#"{"plugin":{}}"#)
        .await
        .unwrap();
    let dev = host_device_with_drives(102, plugin, drive_caps("aaaaaaaaaaaa", 1200));
    store.save_device(&dev).await.unwrap();
    store.ensure_partitions().await.unwrap();

    // Only bool/int/float produce telemetry rows; text (`info`, series 1200) and nulls do not.
    let now = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    let numeric_samples = vec![
        Sample {
            at: now,
            device: DeviceId(102),
            series: SeriesId(1201),
            value: 1.0,
        }, // health
        Sample {
            at: now,
            device: DeviceId(102),
            series: SeriesId(1202),
            value: 42.5,
        }, // temp
    ];
    assert_eq!(store.write_samples(&numeric_samples).await.unwrap(), 2);

    let rows = store
        .read_series(
            DeviceId(102),
            &[SeriesId(1200), SeriesId(1201), SeriesId(1202)],
            now - 60_000,
            now + 60_000,
            6,
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|(s, _)| *s != SeriesId(1200)));
}

#[tokio::test]
async fn replacement_drive_gets_independent_series() {
    let Some(store) = connect_test_store().await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let plugin = "drive-test-replace";
    store
        .upsert_plugin(plugin, "0.1.0", &"33".repeat(32), r#"{"plugin":{}}"#)
        .await
        .unwrap();
    let mut caps = drive_caps("111111111111", 1300);
    let dev1 = host_device_with_drives(103, plugin, caps.clone());
    store.save_device(&dev1).await.unwrap();

    caps.extend(drive_caps("222222222222", 1320));
    let dev2 = host_device_with_drives(103, plugin, caps);
    store.save_device(&dev2).await.unwrap();

    let loaded = store
        .load_devices()
        .await
        .unwrap()
        .into_iter()
        .find(|d| d.id == DeviceId(103))
        .unwrap();
    assert_eq!(loaded.endpoints[0].capabilities.len(), 22);
    let old_temp = loaded.endpoints[0]
        .capabilities
        .iter()
        .find(|c| {
            c.schema.id == CapabilityId::extension("x.host.drive-111111111111-temperature").unwrap()
        })
        .unwrap();
    let new_temp = loaded.endpoints[0]
        .capabilities
        .iter()
        .find(|c| {
            c.schema.id == CapabilityId::extension("x.host.drive-222222222222-temperature").unwrap()
        })
        .unwrap();
    assert_ne!(old_temp.series, new_temp.series);
}

#[tokio::test]
async fn saving_sixteen_drives_stays_under_budget() {
    let Some(store) = connect_test_store().await else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let plugin = "drive-test-sixteen";
    store
        .upsert_plugin(plugin, "0.1.0", &"44".repeat(32), r#"{"plugin":{}}"#)
        .await
        .unwrap();
    let mut caps = Vec::new();
    for i in 0..16i64 {
        caps.extend(drive_caps(&format!("{i:012x}"), 2000 + i * 20));
    }
    let dev = host_device_with_drives(104, plugin, caps);
    let started = std::time::Instant::now();
    store.save_device(&dev).await.unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_millis(500),
        "saving 16 drives took {elapsed:?}"
    );
}
