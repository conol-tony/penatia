//! PostgreSQL storage (DR-0009): one database, schema `app` through role
//! `penatia_app`, schema `telemetry` through role `penatia_telemetry`.
//!
//! This is an adapter, not core code: the core stays in memory and
//! synchronous, and whoever assembles the process (the `penatia` binary)
//! writes through to here. What is stored: the plugin list, the device
//! registry, principals and grants, the audit log, plugin kv, and telemetry
//! samples. What is not: capability *state* — after a restart it is unknown
//! until the plugin reports again.

use std::time::Duration;

use deadpool_postgres::{Manager, ManagerConfig, Pool, RecyclingMethod};
use penatia_core::audit::{AuditEntry, AuditKind, AuditRecord};
use penatia_core::grants::Scope;
use penatia_core::ingest::Sample;
use penatia_core::model::{
    Access, CapabilityId, CapabilityRef, CapabilitySchema, DeviceId, Fidelity, Lifecycle,
    Principal, Privilege, SeriesId, UnixMillis, ValueType,
};
use penatia_core::registry::{Capability, Device, Endpoint};
use tokio_postgres::NoTls;

pub mod agent_updates;
pub mod insights;
pub mod locations;

pub use crate::locations::{
    LocationAuditEvent, LocationAuditPage, LocationAuditQuery, LocationAuditRef,
    LocationAuditSnapshot, LocationAuditTarget, LocationDenialOp, LocationMutation,
    LocationSnapshot, LocationStoreError, MAX_PLACEMENT_SPANS, MAX_TELEMETRY_DEVICES,
    MeasurementStats, MovedDevice, PlaceBucketDevice, PlaceBucketPoint, PlaceBucketsQuery,
    PlaceBucketsResult, PlaceFilter, PlaceManyMutation, PlaceOccupancy, PlacePointsQuery,
    PlacePointsResult, PlaceTelemetrySeries, PlacementCaller, PlacementClock, PlacementSpan,
    PlacementSpanKind, PlacementsQuery, PlacementsResult, PlacementsTarget, PointMoment,
    PointMomentDevice, PointReading, PointReadingReason, RatioSpec, TelemetrySeriesKind,
    UnknownBounds, VisitBounds,
};

/// SQL migrations, embedded so the binary can always say what schema it
/// expects. Applied in name order.
pub const MIGRATIONS: [(&str, &str); 8] = [
    (
        "0001_roles_and_schemas.sql",
        include_str!("../../../migrations/0001_roles_and_schemas.sql"),
    ),
    (
        "0002_app.sql",
        include_str!("../../../migrations/0002_app.sql"),
    ),
    (
        "0003_telemetry.sql",
        include_str!("../../../migrations/0003_telemetry.sql"),
    ),
    (
        "0004_pairings.sql",
        include_str!("../../../migrations/0004_pairings.sql"),
    ),
    (
        "0005_locations.sql",
        include_str!("../../../migrations/0005_locations.sql"),
    ),
    (
        "0006_agent_updates.sql",
        include_str!("../../../migrations/0006_agent_updates.sql"),
    ),
    (
        "0007_insights.sql",
        include_str!("../../../migrations/0007_insights.sql"),
    ),
    (
        "0008_placement_history.sql",
        include_str!("../../../migrations/0008_placement_history.sql"),
    ),
];

#[derive(Clone)]
pub struct Pairing {
    pub enrollment: String,
    pub instance: String,
    pub name: String,
    pub credential: Option<String>,
    pub delivery: Option<String>,
    pub release: Option<String>,
}

impl Store {
    pub async fn pairings(&self) -> Result<Vec<Pairing>> {
        let rows = self.app.get().await?.query(
            "SELECT enrollment, instance, name, credential, delivery, release_token FROM app.pairings",
            &[],
        ).await?;
        Ok(rows
            .iter()
            .map(|row| Pairing {
                enrollment: row.get(0),
                instance: row.get(1),
                name: row.get(2),
                credential: row.get(3),
                delivery: row.get(4),
                release: row.get(5),
            })
            .collect())
    }

    pub async fn approve(&self, p: &Pairing) -> Result<()> {
        self.app
            .get()
            .await?
            .execute(
                "INSERT INTO app.pairings (enrollment, instance, name, credential, delivery)
             VALUES ($1, $2, $3, $4, $5)",
                &[
                    &p.enrollment,
                    &p.instance,
                    &p.name,
                    &p.credential,
                    &p.delivery,
                ],
            )
            .await?;
        Ok(())
    }

    pub async fn retire(&self, p: &Pairing, token: &str, actor: &Principal) -> Result<()> {
        let mut client = self.app.get().await?;
        let tx = client.transaction().await?;
        // Lock order: plugin, location_revision, then affected device rows by ascending ID.
        tx.query(
            "SELECT id FROM app.plugins WHERE id=$1 FOR UPDATE",
            &[&p.instance],
        )
        .await?;
        tx.execute(
            "INSERT INTO app.pairings (enrollment, instance, name, release_token)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (enrollment) DO UPDATE
             SET credential=NULL, delivery=NULL, release_token=EXCLUDED.release_token",
            &[&p.enrollment, &p.instance, &p.name, &token],
        )
        .await?;
        Self::retire_locations_in_tx(&tx, &p.instance, actor).await?;
        tx.commit().await?;
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database: {0}")]
    Database(#[from] tokio_postgres::Error),
    #[error("database pool: {0}")]
    Pool(String),
    #[error("stored data is not valid: {0}")]
    Corrupt(String),
    #[error("{0}")]
    Config(String),
}

impl From<deadpool_postgres::PoolError> for StoreError {
    fn from(err: deadpool_postgres::PoolError) -> Self {
        Self::Pool(err.to_string())
    }
}

type Result<T> = std::result::Result<T, StoreError>;

/// How to reach the database.
#[derive(Clone)]
pub struct DbConfig {
    /// The owner of database `penatia` (or a superuser). Used once at start,
    /// for migrations and to set the two role passwords; never afterwards.
    pub owner_url: String,
    /// Passwords for roles `penatia_app` and `penatia_telemetry`. The
    /// migrations create the roles without one; the deployment chooses.
    pub app_password: String,
    pub telemetry_password: String,
}

/// A stored grant, in the core's terms.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredGrant {
    pub principal: Principal,
    pub scope: Scope,
    pub privilege: Privilege,
    pub expires_at: Option<UnixMillis>,
}

/// One time bucket of one series: the readings that fell in it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bucket {
    /// 0-based position in the requested range.
    pub index: u32,
    pub samples: i64,
    pub avg: f64,
    pub min: f64,
    pub max: f64,
}

/// A principal that can authenticate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredPrincipal {
    pub principal: Principal,
    pub token_sha256: [u8; 32],
}

#[derive(Clone)]
pub struct Store {
    app: Pool,
    telemetry: Pool,
}

fn corrupt(what: impl std::fmt::Display) -> StoreError {
    StoreError::Corrupt(what.to_string())
}

fn pool(owner_url: &str, role: &str, password: &str) -> Result<Pool> {
    let mut config: tokio_postgres::Config = owner_url.parse()?;
    config.user(role).password(password);
    config.connect_timeout(Duration::from_secs(5));
    let manager = Manager::from_config(
        config,
        NoTls,
        ManagerConfig {
            recycling_method: RecyclingMethod::Fast,
        },
    );
    Pool::builder(manager)
        .max_size(4)
        .build()
        .map_err(|err| StoreError::Pool(err.to_string()))
}

fn sql_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// Apply the migrations that are not recorded yet. Returns their names.
async fn migrate(client: &mut tokio_postgres::Client) -> Result<Vec<&'static str>> {
    client
        .batch_execute(
            "CREATE TABLE IF NOT EXISTS public.penatia_migrations (
                 name text PRIMARY KEY,
                 applied_at timestamptz NOT NULL DEFAULT now())",
        )
        .await?;
    let mut applied = Vec::new();
    for (name, sql) in MIGRATIONS {
        let tx = client.transaction().await?;
        // Two processes starting at once must not both apply a migration.
        tx.execute("SELECT pg_advisory_xact_lock(7310001)", &[])
            .await?;
        let done = tx
            .query_opt(
                "SELECT 1 FROM public.penatia_migrations WHERE name = $1",
                &[&name],
            )
            .await?;
        if done.is_some() {
            continue;
        }
        tx.batch_execute(sql).await?;
        tx.execute(
            "INSERT INTO public.penatia_migrations (name) VALUES ($1)",
            &[&name],
        )
        .await?;
        tx.commit().await?;
        applied.push(name);
    }
    Ok(applied)
}

fn lifecycle_name(lifecycle: Lifecycle) -> &'static str {
    match lifecycle {
        Lifecycle::Discovered => "discovered",
        Lifecycle::Adopted => "adopted",
        Lifecycle::Ready => "ready",
        Lifecycle::Unavailable => "unavailable",
        Lifecycle::Disabled => "disabled",
        Lifecycle::Removed => "removed",
    }
}

fn lifecycle_from(name: &str) -> Result<Lifecycle> {
    Ok(match name {
        "discovered" => Lifecycle::Discovered,
        "adopted" => Lifecycle::Adopted,
        "ready" => Lifecycle::Ready,
        "unavailable" => Lifecycle::Unavailable,
        "disabled" => Lifecycle::Disabled,
        "removed" => Lifecycle::Removed,
        other => return Err(corrupt(format!("lifecycle `{other}`"))),
    })
}

fn kind_name(kind: AuditKind) -> &'static str {
    match kind {
        AuditKind::ActionRequested => "action_requested",
        AuditKind::ActionDenied => "action_denied",
        AuditKind::ActionRejected => "action_rejected",
        AuditKind::ActionExpired => "action_expired",
        AuditKind::ActionSucceeded => "action_succeeded",
        AuditKind::ActionFailed => "action_failed",
    }
}

fn kind_from(name: &str) -> Result<AuditKind> {
    Ok(match name {
        "action_requested" => AuditKind::ActionRequested,
        "action_denied" => AuditKind::ActionDenied,
        "action_rejected" => AuditKind::ActionRejected,
        "action_expired" => AuditKind::ActionExpired,
        "action_succeeded" => AuditKind::ActionSucceeded,
        "action_failed" => AuditKind::ActionFailed,
        other => return Err(corrupt(format!("audit kind `{other}`"))),
    })
}

fn privilege_name(privilege: Privilege) -> &'static str {
    match privilege {
        Privilege::View => "view",
        Privilege::Operate => "operate",
        Privilege::Manage => "manage",
        Privilege::Admin => "admin",
    }
}

fn privilege_from(name: &str) -> Result<Privilege> {
    Ok(match name {
        "view" => Privilege::View,
        "operate" => Privilege::Operate,
        "manage" => Privilege::Manage,
        "admin" => Privilege::Admin,
        other => return Err(corrupt(format!("privilege `{other}`"))),
    })
}

/// How a principal is written in `app.audit.principal`.
fn principal_text(principal: &Principal) -> String {
    match principal {
        Principal::User(id) => format!("user:{id}"),
        Principal::Agent(id) => format!("agent:{id}"),
        Principal::Integration(plugin) => format!("integration:{plugin}"),
    }
}

fn principal_from_text(text: &str) -> Result<Principal> {
    let parsed = match text.split_once(':') {
        Some(("user", id)) => id.parse().ok().map(Principal::User),
        Some(("agent", id)) => id.parse().ok().map(Principal::Agent),
        Some(("integration", plugin)) => Some(Principal::Integration(plugin.to_owned())),
        _ => None,
    };
    parsed.ok_or_else(|| corrupt(format!("principal `{text}`")))
}

fn principal_from_row(kind: &str, id: i64, name: &str) -> Result<Principal> {
    Ok(match kind {
        "user" => Principal::User(id),
        "agent" => Principal::Agent(id),
        "integration" => Principal::Integration(name.to_owned()),
        other => return Err(corrupt(format!("principal kind `{other}`"))),
    })
}

impl Store {
    /// Migrate as the owner, set the role passwords, and open the two pools.
    /// Returns the names of the migrations this call applied.
    pub async fn connect(config: &DbConfig) -> Result<(Self, Vec<&'static str>)> {
        let (mut owner, connection) = tokio_postgres::connect(&config.owner_url, NoTls).await?;
        let driver = tokio::spawn(connection);
        let applied = migrate(&mut owner).await?;
        owner
            .batch_execute(&format!(
                "ALTER ROLE penatia_app PASSWORD {};
                 ALTER ROLE penatia_telemetry PASSWORD {};",
                sql_literal(&config.app_password),
                sql_literal(&config.telemetry_password),
            ))
            .await?;
        drop(owner);
        let _ = driver.await;

        let store = Self {
            app: pool(&config.owner_url, "penatia_app", &config.app_password)?,
            telemetry: pool(
                &config.owner_url,
                "penatia_telemetry",
                &config.telemetry_password,
            )?,
        };
        // Fail now, not on the first request, if a role cannot log in.
        drop(store.app.get().await?);
        drop(store.telemetry.get().await?);
        Ok((store, applied))
    }

    // ---- plugins ---------------------------------------------------------

    pub async fn upsert_plugin(
        &self,
        id: &str,
        version: &str,
        sha256: &str,
        manifest_json: &str,
    ) -> Result<()> {
        self.app
            .get()
            .await?
            .execute(
                "INSERT INTO app.plugins (id, version, sha256, manifest)
                 VALUES ($1, $2, $3, ($4::text)::jsonb)
                 ON CONFLICT (id) DO UPDATE
                 SET version = EXCLUDED.version, sha256 = EXCLUDED.sha256,
                     manifest = EXCLUDED.manifest",
                &[&id, &version, &sha256.to_ascii_lowercase(), &manifest_json],
            )
            .await?;
        Ok(())
    }

    /// `state` is one of `installed`, `running`, `disabled`, `failed`.
    pub async fn set_plugin_state(&self, id: &str, state: &str) -> Result<()> {
        self.app
            .get()
            .await?
            .execute(
                "UPDATE app.plugins SET state = $2 WHERE id = $1",
                &[&id, &state],
            )
            .await?;
        Ok(())
    }

    // ---- registry --------------------------------------------------------

    /// Write a device with the ids the core gave it. Idempotent.
    pub async fn save_device(&self, device: &Device) -> Result<()> {
        let mut client = self.app.get().await?;
        let tx = client.transaction().await?;
        tx.query(
            "SELECT id FROM app.plugins WHERE id=$1 FOR UPDATE",
            &[&device.plugin],
        )
        .await?;
        let removed = tx
            .query_opt(
                "SELECT 1 FROM app.pairings WHERE instance=$1 AND release_token IS NOT NULL",
                &[&device.plugin],
            )
            .await?
            .is_some();
        let lifecycle = if removed {
            Lifecycle::Removed
        } else {
            device.lifecycle
        };
        tx.execute(
            "INSERT INTO app.devices (id, plugin_id, key, name, vendor, model, lifecycle)
             OVERRIDING SYSTEM VALUE VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (id) DO UPDATE
             SET name = EXCLUDED.name, vendor = EXCLUDED.vendor, model = EXCLUDED.model,
                 lifecycle = EXCLUDED.lifecycle WHERE app.devices.lifecycle <> 'removed'",
            &[
                &device.id.0,
                &device.plugin,
                &device.key,
                &device.name,
                &device.vendor,
                &device.model,
                &lifecycle_name(lifecycle),
            ],
        )
        .await?;
        for endpoint in &device.endpoints {
            let number = i32::from(endpoint.number);
            tx.execute(
                "INSERT INTO app.endpoints (device_id, number, device_type, label)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT (device_id, number) DO UPDATE
                 SET device_type = EXCLUDED.device_type, label = EXCLUDED.label",
                &[
                    &device.id.0,
                    &number,
                    &endpoint.device_type.map(i64::from),
                    &endpoint.label,
                ],
            )
            .await?;
            for capability in &endpoint.capabilities {
                let schema = &capability.schema;
                let (cluster, attribute, extension) = match &schema.id {
                    CapabilityId::Matter { cluster, attribute } => {
                        (Some(i64::from(*cluster)), Some(i64::from(*attribute)), None)
                    }
                    CapabilityId::Extension(name) => (None, None, Some(name.as_str())),
                };
                let value_type = match schema.value_type {
                    ValueType::Bool => "bool",
                    ValueType::Int => "int",
                    ValueType::Float => "float",
                    ValueType::Text => "text",
                };
                let fidelity = match schema.fidelity {
                    Fidelity::Reported => "reported",
                    Fidelity::Assumed => "assumed",
                };
                tx.execute(
                    "INSERT INTO app.capabilities
                         (id, device_id, endpoint, cluster, attribute, extension, value_type,
                          readable, writable, reportable, nullable, unit, min_value, max_value,
                          fidelity)
                     OVERRIDING SYSTEM VALUE
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
                     ON CONFLICT (id) DO UPDATE
                     SET value_type = EXCLUDED.value_type, readable = EXCLUDED.readable,
                         writable = EXCLUDED.writable, reportable = EXCLUDED.reportable,
                         nullable = EXCLUDED.nullable, unit = EXCLUDED.unit,
                         min_value = EXCLUDED.min_value, max_value = EXCLUDED.max_value,
                         fidelity = EXCLUDED.fidelity",
                    &[
                        &capability.series.0,
                        &device.id.0,
                        &number,
                        &cluster,
                        &attribute,
                        &extension,
                        &value_type,
                        &schema.access.readable,
                        &schema.access.writable,
                        &schema.access.reportable,
                        &schema.access.nullable,
                        &schema.unit,
                        &schema.min,
                        &schema.max,
                        &fidelity,
                    ],
                )
                .await?;
            }
        }
        // The core chose the ids; keep the identity sequences ahead of them.
        tx.batch_execute(
            "SELECT setval(pg_get_serial_sequence('app.devices', 'id'),
                           (SELECT max(id) FROM app.devices));
             SELECT setval(pg_get_serial_sequence('app.capabilities', 'id'),
                           (SELECT max(id) FROM app.capabilities));",
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Every stored device, with the ids it was saved under.
    pub async fn load_devices(&self) -> Result<Vec<Device>> {
        let client = self.app.get().await?;
        let mut devices = Vec::new();
        let rows = client
            .query(
                "SELECT id, plugin_id, key, name, vendor, model, lifecycle
                 FROM app.devices ORDER BY id",
                &[],
            )
            .await?;
        for row in rows {
            let id: i64 = row.get(0);
            let mut endpoints = Vec::new();
            let endpoint_rows = client
                .query(
                    "SELECT number, device_type, label FROM app.endpoints
                     WHERE device_id = $1 ORDER BY number",
                    &[&id],
                )
                .await?;
            for endpoint in endpoint_rows {
                let number: i32 = endpoint.get(0);
                let device_type: Option<i64> = endpoint.get(1);
                let capability_rows = client
                    .query(
                        "SELECT id, cluster, attribute, extension, value_type, readable,
                                writable, reportable, nullable, unit, min_value, max_value,
                                fidelity
                         FROM app.capabilities WHERE device_id = $1 AND endpoint = $2
                         ORDER BY id",
                        &[&id, &number],
                    )
                    .await?;
                let mut capabilities = Vec::new();
                for c in capability_rows {
                    let cluster: Option<i64> = c.get(1);
                    let attribute: Option<i64> = c.get(2);
                    let extension: Option<String> = c.get(3);
                    let capability_id = match (cluster, attribute, extension) {
                        (Some(cluster), Some(attribute), None) => CapabilityId::Matter {
                            cluster: u32::try_from(cluster).map_err(corrupt)?,
                            attribute: u32::try_from(attribute).map_err(corrupt)?,
                        },
                        (None, None, Some(name)) => {
                            CapabilityId::extension(&name).map_err(corrupt)?
                        }
                        _ => return Err(corrupt("a capability with no id")),
                    };
                    let value_type = match c.get::<_, &str>(4) {
                        "bool" => ValueType::Bool,
                        "int" => ValueType::Int,
                        "float" => ValueType::Float,
                        "text" => ValueType::Text,
                        other => return Err(corrupt(format!("value type `{other}`"))),
                    };
                    let fidelity = match c.get::<_, &str>(12) {
                        "reported" => Fidelity::Reported,
                        "assumed" => Fidelity::Assumed,
                        other => return Err(corrupt(format!("fidelity `{other}`"))),
                    };
                    capabilities.push(Capability {
                        series: SeriesId(c.get(0)),
                        schema: CapabilitySchema {
                            id: capability_id,
                            value_type,
                            access: Access {
                                readable: c.get(5),
                                writable: c.get(6),
                                reportable: c.get(7),
                                nullable: c.get(8),
                            },
                            unit: c.get(9),
                            min: c.get(10),
                            max: c.get(11),
                            fidelity,
                        },
                    });
                }
                endpoints.push(Endpoint {
                    number: u16::try_from(number).map_err(corrupt)?,
                    device_type: device_type
                        .map(u32::try_from)
                        .transpose()
                        .map_err(corrupt)?,
                    label: endpoint.get(2),
                    capabilities,
                });
            }
            devices.push(Device {
                id: DeviceId(id),
                plugin: row.get(1),
                key: row.get(2),
                name: row.get(3),
                vendor: row.get(4),
                model: row.get(5),
                lifecycle: lifecycle_from(row.get(6))?,
                endpoints,
            });
        }
        Ok(devices)
    }

    // ---- principals and grants ---------------------------------------------

    /// Find or create the principal `(kind, name)` and set its token hash.
    /// Returns its id. `kind` is `user` or `agent`.
    pub async fn ensure_principal(
        &self,
        kind: &str,
        name: &str,
        token_sha256: &[u8; 32],
    ) -> Result<i64> {
        let mut client = self.app.get().await?;
        let tx = client.transaction().await?;
        let existing = tx
            .query_opt(
                "SELECT id FROM app.principals
                 WHERE kind = $1 AND name = $2 AND revoked_at IS NULL ORDER BY id LIMIT 1",
                &[&kind, &name],
            )
            .await?;
        let token = token_sha256.as_slice();
        let id: i64 = match existing {
            Some(row) => {
                let id = row.get(0);
                tx.execute(
                    "UPDATE app.principals SET token_sha256 = $2 WHERE id = $1",
                    &[&id, &token],
                )
                .await?;
                id
            }
            None => tx
                .query_one(
                    "INSERT INTO app.principals (kind, name, token_sha256)
                     VALUES ($1, $2, $3) RETURNING id",
                    &[&kind, &name, &token],
                )
                .await?
                .get(0),
        };
        tx.commit().await?;
        Ok(id)
    }

    /// Every principal that is not revoked and has a token.
    pub async fn principals(&self) -> Result<Vec<StoredPrincipal>> {
        let rows = self
            .app
            .get()
            .await?
            .query(
                "SELECT id, kind, name, token_sha256 FROM app.principals
                 WHERE revoked_at IS NULL AND token_sha256 IS NOT NULL ORDER BY id",
                &[],
            )
            .await?;
        rows.iter()
            .map(|row| {
                let token: &[u8] = row.get(3);
                Ok(StoredPrincipal {
                    principal: principal_from_row(row.get(1), row.get(0), row.get(2))?,
                    token_sha256: token.try_into().map_err(corrupt)?,
                })
            })
            .collect()
    }

    /// Make sure `principal_id` holds `privilege` on everything.
    pub async fn ensure_grant_on_all(&self, principal_id: i64, privilege: Privilege) -> Result<()> {
        self.app
            .get()
            .await?
            .execute(
                "INSERT INTO app.grants (principal_id, scope, privilege)
                 SELECT $1, 'all', $2
                 WHERE NOT EXISTS (
                     SELECT FROM app.grants
                     WHERE principal_id = $1 AND scope = 'all' AND privilege = $2
                       AND expires_at IS NULL)",
                &[&principal_id, &privilege_name(privilege)],
            )
            .await?;
        Ok(())
    }

    /// The grants of principals that are not revoked. Scopes the skeleton
    /// does not load yet (`capability_type`, `capability`) are skipped with a
    /// warning: skipping a grant can only deny.
    pub async fn load_grants(&self) -> Result<Vec<StoredGrant>> {
        let rows = self
            .app
            .get()
            .await?
            .query(
                "SELECT p.id, p.kind, p.name, g.scope, g.device_id, g.endpoint, g.privilege,
                        (extract(epoch FROM g.expires_at) * 1000)::bigint
                 FROM app.grants g JOIN app.principals p ON p.id = g.principal_id
                 WHERE p.revoked_at IS NULL ORDER BY g.id",
                &[],
            )
            .await?;
        let mut grants = Vec::new();
        for row in rows {
            let device: Option<i64> = row.get(4);
            let endpoint: Option<i32> = row.get(5);
            let scope = match (row.get::<_, &str>(3), device, endpoint) {
                ("all", _, _) => Scope::All,
                ("device", Some(device), _) => Scope::Device(DeviceId(device)),
                ("endpoint", Some(device), Some(endpoint)) => {
                    Scope::Endpoint(DeviceId(device), u16::try_from(endpoint).map_err(corrupt)?)
                }
                (other, _, _) => {
                    tracing::warn!(scope = other, "grant scope not loaded yet; skipped");
                    continue;
                }
            };
            grants.push(StoredGrant {
                principal: principal_from_row(row.get(1), row.get(0), row.get(2))?,
                scope,
                privilege: privilege_from(row.get(6))?,
                expires_at: row.get(7),
            });
        }
        Ok(grants)
    }

    // ---- audit -------------------------------------------------------------

    /// Append one record; returns its sequence number.
    pub async fn append_audit(&self, entry: &AuditEntry) -> Result<u64> {
        #[allow(clippy::cast_precision_loss)]
        let at = entry.at as f64;
        let command = entry
            .command
            .map(i64::try_from)
            .transpose()
            .map_err(corrupt)?;
        let row = self
            .app
            .get()
            .await?
            .query_one(
                "INSERT INTO app.audit
                     (at, principal, kind, device_id, endpoint, capability, command, detail)
                 VALUES (to_timestamp($1::float8 / 1000.0), $2, $3, $4, $5, $6, $7, $8)
                 RETURNING seq",
                &[
                    &at,
                    &principal_text(&entry.principal),
                    &kind_name(entry.kind),
                    &entry.target.device.0,
                    &i32::from(entry.target.endpoint),
                    &entry.target.capability.to_string(),
                    &command,
                    &entry.detail,
                ],
            )
            .await?;
        u64::try_from(row.get::<_, i64>(0)).map_err(corrupt)
    }

    /// The newest `limit` records, oldest first.
    pub async fn recent_audit(&self, limit: u32) -> Result<Vec<AuditRecord>> {
        let rows = self
            .app
            .get()
            .await?
            .query(
                "SELECT seq, (extract(epoch FROM at) * 1000)::bigint, principal, kind,
                        device_id, endpoint, capability, command, detail
                 FROM app.audit ORDER BY seq DESC LIMIT $1",
                &[&i64::from(limit)],
            )
            .await?;
        let mut records = Vec::with_capacity(rows.len());
        for row in rows.iter().rev() {
            let (Some(device), Some(endpoint), Some(capability)) = (
                row.get::<_, Option<i64>>(4),
                row.get::<_, Option<i32>>(5),
                row.get::<_, Option<&str>>(6),
            ) else {
                continue;
            };
            records.push(AuditRecord {
                seq: u64::try_from(row.get::<_, i64>(0)).map_err(corrupt)?,
                entry: AuditEntry {
                    at: row.get(1),
                    principal: principal_from_text(row.get(2))?,
                    kind: kind_from(row.get(3))?,
                    target: CapabilityRef {
                        device: DeviceId(device),
                        endpoint: u16::try_from(endpoint).map_err(corrupt)?,
                        capability: capability.parse().map_err(corrupt)?,
                    },
                    command: row
                        .get::<_, Option<i64>>(7)
                        .map(u64::try_from)
                        .transpose()
                        .map_err(corrupt)?,
                    detail: row.get(8),
                },
            });
        }
        Ok(records)
    }

    // ---- plugin kv ---------------------------------------------------------

    pub async fn kv_get(&self, plugin: &str, key: &str) -> Result<Option<Vec<u8>>> {
        let row = self
            .app
            .get()
            .await?
            .query_opt(
                "SELECT value FROM app.plugin_kv WHERE plugin_id = $1 AND key = $2",
                &[&plugin, &key],
            )
            .await?;
        Ok(row.map(|row| row.get(0)))
    }

    pub async fn kv_set(&self, plugin: &str, key: &str, value: &[u8]) -> Result<()> {
        self.app
            .get()
            .await?
            .execute(
                "INSERT INTO app.plugin_kv (plugin_id, key, value) VALUES ($1, $2, $3)
                 ON CONFLICT (plugin_id, key) DO UPDATE
                 SET value = EXCLUDED.value, updated_at = now()",
                &[&plugin, &key, &value],
            )
            .await?;
        Ok(())
    }

    pub async fn kv_delete(&self, plugin: &str, key: &str) -> Result<()> {
        self.app
            .get()
            .await?
            .execute(
                "DELETE FROM app.plugin_kv WHERE plugin_id = $1 AND key = $2",
                &[&plugin, &key],
            )
            .await?;
        Ok(())
    }

    // ---- telemetry ---------------------------------------------------------

    /// Create the day partitions for today and tomorrow (UTC). Returns their
    /// names.
    pub async fn ensure_partitions(&self) -> Result<Vec<String>> {
        let rows = self
            .telemetry
            .get()
            .await?
            .query(
                "SELECT telemetry.ensure_partition((now() AT TIME ZONE 'UTC')::date + d)
                 FROM generate_series(0, 1) AS d",
                &[],
            )
            .await?;
        Ok(rows.iter().map(|row| row.get(0)).collect())
    }

    /// Downsample raw telemetry: split `[from, to)` into `buckets` equal
    /// spans and aggregate each series per span. Buckets with no reading are
    /// absent. Read as `penatia_app`, which may only SELECT telemetry; the
    /// day partitions are pruned by the time bounds.
    pub async fn read_series(
        &self,
        device: DeviceId,
        series: &[SeriesId],
        from: UnixMillis,
        to: UnixMillis,
        buckets: u32,
    ) -> Result<Vec<(SeriesId, Vec<Bucket>)>> {
        if series.is_empty() || to <= from || buckets == 0 {
            return Ok(Vec::new());
        }
        let metrics: Vec<i64> = series.iter().map(|s| s.0).collect();
        #[allow(clippy::cast_precision_loss)]
        let (from, to) = (from as f64, to as f64);
        let rows = self
            .app
            .get()
            .await?
            .query(
                "SELECT metric_id,
                        width_bucket((extract(epoch FROM ts) * 1000)::float8,
                                     $3::float8, $4::float8, $5::int4) AS bucket,
                        count(*), avg(value), min(value), max(value)
                 FROM telemetry.telemetry
                 WHERE device_id = $1 AND metric_id = ANY($2)
                   AND ts >= to_timestamp($3::float8 / 1000.0)
                   AND ts < to_timestamp($4::float8 / 1000.0)
                 GROUP BY metric_id, bucket ORDER BY metric_id, bucket",
                &[
                    &device.0,
                    &metrics,
                    &from,
                    &to,
                    &i32::try_from(buckets).map_err(corrupt)?,
                ],
            )
            .await?;
        let mut result: Vec<(SeriesId, Vec<Bucket>)> = Vec::new();
        for row in rows {
            let metric = SeriesId(row.get(0));
            // width_bucket counts from 1; rounding at the upper bound can give
            // buckets + 1.
            let index = u32::try_from(row.get::<_, i32>(1).clamp(1, i32::MAX) - 1)
                .map_err(corrupt)?
                .min(buckets - 1);
            let bucket = Bucket {
                index,
                samples: row.get(2),
                avg: row.get(3),
                min: row.get(4),
                max: row.get(5),
            };
            match result.last_mut() {
                Some((last, points)) if *last == metric => points.push(bucket),
                _ => result.push((metric, vec![bucket])),
            }
        }
        Ok(result)
    }

    /// One batch, one statement. (A multi-row INSERT, not COPY yet.)
    pub async fn write_samples(&self, samples: &[Sample]) -> Result<u64> {
        if samples.is_empty() {
            return Ok(0);
        }
        #[allow(clippy::cast_precision_loss)]
        let at: Vec<f64> = samples.iter().map(|s| s.at as f64).collect();
        let devices: Vec<i64> = samples.iter().map(|s| s.device.0).collect();
        let metrics: Vec<i64> = samples.iter().map(|s| s.series.0).collect();
        let values: Vec<f64> = samples.iter().map(|s| s.value).collect();
        let written = self
            .telemetry
            .get()
            .await?
            .execute(
                "INSERT INTO telemetry.telemetry (ts, device_id, metric_id, value)
                 SELECT to_timestamp(t / 1000.0), d, m, v
                 FROM unnest($1::float8[], $2::int8[], $3::int8[], $4::float8[]) AS s (t, d, m, v)",
                &[&at, &devices, &metrics, &values],
            )
            .await?;
        Ok(written)
    }
}
