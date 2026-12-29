//! `penatia serve`: the gateway.
//!
//! With `--config` it is the whole service: PostgreSQL (migrations applied at
//! start), the configured plugins under the plugin runner, and the HTTP API.
//! Without it, it is the HTTP API on an empty in-memory core — a way to poke
//! at the API with nothing else installed.

mod provision;
mod updates;

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use penatia_app_http::{
    AgentUpdatesService, App, Dispatch, History, HistoryBucket, HistoryQuery, LocationAuditEvent,
    LocationAuditRef, LocationAuditSnapshot, LocationAuditTarget, LocationDenialOp,
    LocationMutation, LocationServiceError, LocationSnapshot, LocationsService, Tokens,
};
use penatia_core::Core;
use penatia_core::audit::{AuditError, MemoryAudit};
use penatia_core::grants::Scope;
use penatia_core::ingest::Sample;
use penatia_core::model::{Principal, Privilege};
use penatia_plugin_host::artifact::{self, TrustedKeys};
use penatia_plugin_host::bridge::{self, CoreSink, unix_now};
use penatia_plugin_host::io::{IoError, KvStore};
use penatia_plugin_host::runner::{self, PluginHandle, RestartPolicy, RunnerConfig, Sink, Status};
use penatia_plugin_host::serial::SystemSerial;
use penatia_plugin_host::session;
use penatia_plugin_host::types::{DeviceDecl, Effect, Observation};
use penatia_plugin_host::{Manifest, PluginRuntime};
use penatia_store::{DbConfig, Store};
use serde::Deserialize;
use tokio::runtime::Handle;

#[derive(clap::Args)]
pub struct ServeArgs {
    /// Address for the HTTP API. Plain HTTP: keep it on loopback, or behind
    /// something that adds TLS.
    #[arg(long, default_value = "127.0.0.1:8080")]
    listen: SocketAddr,
    /// The configuration file: principals and plugins. With it, the database
    /// is required (PENATIA_DATABASE_URL, PENATIA_APP_DB_PASSWORD,
    /// PENATIA_TELEMETRY_DB_PASSWORD).
    #[arg(long, env = "PENATIA_CONFIG")]
    config: Option<PathBuf>,
    /// The built web UI to serve at `/` (the directory holding index.html).
    /// Without it only the API is served.
    #[arg(long, env = "PENATIA_WEB_DIR")]
    web_dir: Option<PathBuf>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Hex Ed25519 public keys trusted to sign plugins.
    #[serde(default)]
    trusted_keys: Vec<String>,
    /// Optional override for Ed25519 public keys trusted to sign agent releases.
    /// Absent inherits built-in keys; explicit empty list disables offers/uploads.
    #[serde(default)]
    agent_release_keys: Option<Vec<String>>,
    #[serde(default, rename = "principal")]
    principals: Vec<PrincipalConfig>,
    #[serde(default, rename = "plugin")]
    plugins: Vec<PluginConfig>,
    /// Optional Insights configuration; disabled unless enabled here.
    #[serde(default)]
    insights: InsightsConfig,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct InsightsConfig {
    #[serde(default)]
    enabled: bool,
    /// The `name` of the one `[[principal]]` (kind `user`) that may use Insights.
    #[serde(default)]
    owner: Option<String>,
    /// The one address the owner's browser uses, `scheme://host[:port]`.
    #[serde(default)]
    origin: Option<String>,
}

/// Someone who may call the API. Seeded into `app.principals` / `app.grants`
/// at start; the database is what is evaluated.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct PrincipalConfig {
    name: String,
    kind: PrincipalKind,
    /// The environment variable holding the bearer token. The token itself
    /// never goes in the file; only its SHA-256 is stored.
    token_env: String,
    /// The privilege granted on everything.
    grant: GrantLevel,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum PrincipalKind {
    User,
    Agent,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum GrantLevel {
    View,
    Operate,
    Manage,
    Admin,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct SessionConfig {
    bind: SocketAddr,
    key_env: String,
    discovery: Option<SocketAddr>,
    host_env: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct PluginConfig {
    session: Option<SessionConfig>,
    /// Additional template on the shared discovery listener. Never start a placeholder.
    #[serde(default)]
    enrollment_only: bool,
    /// The packaged `plugin.toml`; the component is next to it.
    manifest: PathBuf,
    /// The installed name. Defaults to the plugin id.
    instance: Option<String>,
    /// Detached Ed25519 signature over the component (64 raw bytes).
    signature: Option<PathBuf>,
    /// Run a component with no signature. For development.
    #[serde(default)]
    allow_unsigned: bool,
    /// Adopt the devices the plugin declares. Adoption is the owner's
    /// decision; this file is where the owner makes it for now.
    #[serde(default)]
    auto_adopt: bool,
    /// The owner's serial grant. Replaces the manifest's list.
    serial: Option<Vec<String>>,
    #[serde(default)]
    settings: BTreeMap<String, String>,
}

pub fn parse_config(text: &str) -> Result<Config> {
    toml::from_str(text).context("the configuration file is not valid")
}

fn env(name: &str) -> Result<String> {
    match std::env::var(name) {
        Ok(value) if !value.is_empty() => Ok(value),
        _ => bail!("the environment variable {name} is not set"),
    }
}

async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    // As PID 1 in a container a signal with no handler is ignored, so SIGTERM
    // has to be asked for.
    let mut terminate = signal(SignalKind::terminate()).ok();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        () = async {
            match terminate.as_mut() {
                Some(terminate) => { terminate.recv().await; }
                None => std::future::pending().await,
            }
        } => {}
    }
    tracing::info!("shutting down");
}

pub fn serve(args: &ServeArgs) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    match &args.config {
        None => runtime.block_on(serve_in_memory(args)),
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("reading {}", path.display()))?;
            let config = parse_config(&text)?;
            let service = runtime.block_on(start(&config, args))?;
            let served = runtime.block_on(service.http);
            // Plugins stop on this thread, outside the runtime: their sinks
            // block on it for the last writes.
            let running = service
                .plugins
                .lock()
                .map(|mut plugins| std::mem::take(&mut *plugins))
                .unwrap_or_default();
            for (name, handle) in running {
                tracing::info!(plugin = %name, "stopping");
                handle.shutdown();
            }
            runtime.block_on(flush_telemetry(&service.core, &service.store));
            served?.context("serving HTTP")
        }
    }
}

/// The API on an empty core: no database, no plugins.
async fn serve_in_memory(args: &ServeArgs) -> Result<()> {
    let listen = args.listen;
    let mut core = Core::in_memory();
    let mut tokens = Tokens::new();
    match std::env::var("PENATIA_DEV_TOKEN") {
        Ok(token) if !token.is_empty() => {
            let owner = Principal::User(1);
            core.grants_mut()
                .grant(owner.clone(), Scope::All, Privilege::Admin, None);
            tokens.insert(&token, owner);
        }
        _ => tracing::warn!("PENATIA_DEV_TOKEN is not set: the API will refuse every request"),
    }
    tracing::warn!("no --config: state is in memory, no database, no plugins");
    let app = App {
        core: Arc::new(Mutex::new(core)),
        tokens: Arc::new(tokens),
        catalog: Arc::default(),
        provision: None,
        dispatch: None,
        history: None,
        locations: None,
        updates: None,
        web: web_dir(args),
    };
    let listener = tokio::net::TcpListener::bind(listen).await?;
    tracing::info!(%listen, "HTTP API listening");
    penatia_app_http::serve(listener, app, shutdown_signal())
        .await
        .context("serving HTTP")
}

type Plugins = Arc<Mutex<HashMap<String, PluginHandle>>>;

struct Service {
    core: Arc<Mutex<Core>>,
    store: Store,
    plugins: Plugins,
    http: tokio::task::JoinHandle<std::io::Result<()>>,
}

async fn connect(config: &DbConfig) -> Result<Store> {
    // The database may still be starting (compose brings both up together).
    let mut attempt = 0;
    loop {
        match Store::connect(config).await {
            Ok((store, applied)) => {
                for name in applied {
                    tracing::info!(migration = name, "applied");
                }
                return Ok(store);
            }
            Err(err) if attempt < 15 => {
                attempt += 1;
                tracing::warn!(%err, attempt, "database not ready; retrying");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(err) => return Err(err).context("connecting to the database"),
        }
    }
}

/// The web UI directory, if it is there to serve.
fn web_dir(args: &ServeArgs) -> Option<PathBuf> {
    let dir = args.web_dir.clone()?;
    if dir.join("index.html").is_file() {
        tracing::info!(dir = %dir.display(), "serving the web UI");
        Some(dir)
    } else {
        tracing::warn!(dir = %dir.display(), "no index.html there: the web UI is not served");
        None
    }
}

/// Locations service backed by PostgreSQL `Store`.
struct StoreLocations(Store);

fn map_location_store_error(err: penatia_store::LocationStoreError) -> LocationServiceError {
    use penatia_store::LocationStoreError;
    match err {
        LocationStoreError::StaleRevision => LocationServiceError::StaleRevision,
        LocationStoreError::NotFound(msg) => LocationServiceError::NotFound(msg.to_owned()),
        LocationStoreError::DuplicateName(msg) => {
            LocationServiceError::DuplicateName(msg.to_owned())
        }
        LocationStoreError::Limit(msg) => LocationServiceError::Limit(msg.to_owned()),
        LocationStoreError::NotEmpty {
            device_count,
            room_count,
        } => LocationServiceError::NotEmpty {
            device_count,
            room_count,
        },
        LocationStoreError::RegistrationPending => LocationServiceError::RegistrationPending,
        LocationStoreError::InvalidName => LocationServiceError::InvalidName,
        LocationStoreError::RoomNotInSite => LocationServiceError::RoomNotInSite,
        LocationStoreError::InvalidBatch(msg) => LocationServiceError::InvalidBatch(msg.to_owned()),
        LocationStoreError::Unavailable(err) => {
            tracing::warn!(%err, "locations storage error");
            LocationServiceError::Unavailable
        }
    }
}

impl LocationsService for StoreLocations {
    fn snapshot(
        &self,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = Result<LocationSnapshot, LocationServiceError>> + Send + '_>,
    > {
        Box::pin(async move {
            let snap = self
                .0
                .locations_snapshot()
                .await
                .map_err(map_location_store_error)?;
            Ok(LocationSnapshot {
                revision: snap.revision,
                catalog: snap.catalog,
            })
        })
    }

    fn apply(
        &self,
        principal: Principal,
        expected_revision: i64,
        change: penatia_core::locations::LocationChange,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = Result<LocationMutation, LocationServiceError>> + Send + '_>,
    > {
        Box::pin(async move {
            let m = self
                .0
                .apply_location_change(&principal, expected_revision, &change)
                .await
                .map_err(map_location_store_error)?;
            Ok(LocationMutation {
                revision: m.revision,
                changed: m.changed,
                id: m.id,
            })
        })
    }

    fn place_many(
        &self,
        principal: Principal,
        expected_revision: i64,
        placements: Vec<penatia_core::locations::PlaceEntry>,
    ) -> std::pin::Pin<
        Box<
            dyn Future<Output = Result<penatia_app_http::PlaceManyMutation, LocationServiceError>>
                + Send
                + '_,
        >,
    > {
        Box::pin(async move {
            let m = self
                .0
                .place_many(&principal, expected_revision, &placements)
                .await
                .map_err(map_location_store_error)?;
            Ok(penatia_app_http::PlaceManyMutation {
                revision: m.revision,
                changed: m.changed,
                id: m.id,
                moved: m
                    .moved
                    .into_iter()
                    .map(|d| penatia_app_http::MovedDevice {
                        device_id: d.device_id,
                        from: d.from,
                    })
                    .collect(),
                unchanged: m.unchanged,
            })
        })
    }

    fn placements(
        &self,
        query: penatia_app_http::PlacementsQuery,
    ) -> std::pin::Pin<
        Box<
            dyn Future<Output = Result<penatia_app_http::PlacementsResult, LocationServiceError>>
                + Send
                + '_,
        >,
    > {
        Box::pin(async move {
            let map_place = |p: penatia_app_http::PlaceFilter| match p {
                penatia_app_http::PlaceFilter::Site(s) => penatia_store::PlaceFilter::Site(s),
                penatia_app_http::PlaceFilter::Room(s, r) => penatia_store::PlaceFilter::Room(s, r),
                penatia_app_http::PlaceFilter::Direct(s) => penatia_store::PlaceFilter::Direct(s),
                penatia_app_http::PlaceFilter::Unassigned => penatia_store::PlaceFilter::Unassigned,
            };
            let store_query = penatia_store::PlacementsQuery {
                target: match query.target {
                    penatia_app_http::PlacementsTarget::Device(d) => {
                        penatia_store::PlacementsTarget::Device(d)
                    }
                    penatia_app_http::PlacementsTarget::Place(p) => {
                        penatia_store::PlacementsTarget::Place(map_place(p))
                    }
                },
                from: query.from,
                to: query.to,
                now: query.now,
                caller: match query.caller {
                    penatia_app_http::PlacementCaller::Admin {
                        visible_active_devices,
                    } => penatia_store::PlacementCaller::Admin {
                        visible_active_devices: Some(visible_active_devices),
                    },
                    penatia_app_http::PlacementCaller::Reader {
                        visible_active_devices,
                    } => penatia_store::PlacementCaller::Reader {
                        visible_active_devices,
                    },
                },
            };
            let res = self
                .0
                .placement_spans(&store_query)
                .await
                .map_err(map_location_store_error)?;
            Ok(penatia_app_http::PlacementsResult {
                known_since: res.known_since,
                from: res.from,
                to: res.to,
                spans: res
                    .spans
                    .into_iter()
                    .map(|s| penatia_app_http::PlacementSpan {
                        device_id: s.device_id,
                        retired: s.retired,
                        kind: match s.kind {
                            penatia_store::PlacementSpanKind::Placed => {
                                penatia_app_http::PlacementSpanKind::Placed
                            }
                            penatia_store::PlacementSpanKind::Unassigned => {
                                penatia_app_http::PlacementSpanKind::Unassigned
                            }
                            penatia_store::PlacementSpanKind::Unknown => {
                                penatia_app_http::PlacementSpanKind::Unknown
                            }
                        },
                        site_id: s.site_id,
                        room_id: s.room_id,
                        from: s.from,
                        to: s.to,
                        since_at_least: s.since_at_least,
                        from_revision: s.from_revision,
                        to_revision: s.to_revision,
                    })
                    .collect(),
                place: res.place.map(|p| penatia_app_http::PlaceOccupancy {
                    ever_occupied: p.ever_occupied,
                }),
                truncated: res.truncated,
            })
        })
    }

    fn place_buckets(
        &self,
        query: penatia_app_http::PlaceBucketsQuery,
    ) -> std::pin::Pin<
        Box<
            dyn Future<Output = Result<penatia_app_http::PlaceBucketsResult, LocationServiceError>>
                + Send
                + '_,
        >,
    > {
        Box::pin(async move {
            let store_query = penatia_store::PlaceBucketsQuery {
                place: match query.place {
                    penatia_app_http::PlaceFilter::Site(s) => penatia_store::PlaceFilter::Site(s),
                    penatia_app_http::PlaceFilter::Room(s, r) => {
                        penatia_store::PlaceFilter::Room(s, r)
                    }
                    penatia_app_http::PlaceFilter::Direct(s) => {
                        penatia_store::PlaceFilter::Direct(s)
                    }
                    penatia_app_http::PlaceFilter::Unassigned => {
                        penatia_store::PlaceFilter::Unassigned
                    }
                },
                capabilities: query.capabilities,
                ratios: query
                    .ratios
                    .into_iter()
                    .map(|r| penatia_store::RatioSpec {
                        numerator: r.numerator,
                        denominator: r.denominator,
                    })
                    .collect(),
                from: query.from,
                to: query.to,
                buckets: query.buckets,
                after_device: query.after_device,
                caller: match query.caller {
                    penatia_app_http::PlacementCaller::Admin {
                        visible_active_devices,
                    } => penatia_store::PlacementCaller::Admin {
                        visible_active_devices: Some(visible_active_devices),
                    },
                    penatia_app_http::PlacementCaller::Reader {
                        visible_active_devices,
                    } => penatia_store::PlacementCaller::Reader {
                        visible_active_devices,
                    },
                },
                allowed_active_caps: Some(query.allowed_active_caps),
            };
            let res = self
                .0
                .place_buckets(&store_query)
                .await
                .map_err(map_location_store_error)?;
            Ok(penatia_app_http::PlaceBucketsResult {
                place: res.place,
                from: res.from,
                to: res.to,
                bucket_ms: res.bucket_ms,
                devices: res
                    .devices
                    .into_iter()
                    .map(|d| penatia_app_http::PlaceBucketDevice {
                        device: d.device,
                        current: d.current,
                        retired: d.retired,
                        visits: d
                            .visits
                            .into_iter()
                            .map(|v| penatia_app_http::VisitBounds {
                                from: v.from,
                                to: v.to,
                            })
                            .collect(),
                        unknown: d
                            .unknown
                            .into_iter()
                            .map(|u| penatia_app_http::UnknownBounds {
                                from: u.from,
                                to: u.to,
                            })
                            .collect(),
                        series: d
                            .series
                            .into_iter()
                            .map(|s| penatia_app_http::PlaceTelemetrySeries {
                                kind: match s.kind {
                                    penatia_store::TelemetrySeriesKind::Capability => {
                                        penatia_app_http::TelemetrySeriesKind::Capability
                                    }
                                    penatia_store::TelemetrySeriesKind::Ratio => {
                                        penatia_app_http::TelemetrySeriesKind::Ratio
                                    }
                                },
                                endpoint: s.endpoint,
                                capability: s.capability,
                                unit: s.unit,
                                samples: s.samples,
                                last_at: s.last_at,
                                points: s
                                    .points
                                    .into_iter()
                                    .map(|p| penatia_app_http::PlaceBucketPoint {
                                        index: p.index,
                                        avg: p.avg,
                                        min: p.min,
                                        max: p.max,
                                        n: p.n,
                                        peak_at: p.peak_at,
                                    })
                                    .collect(),
                            })
                            .collect(),
                    })
                    .collect(),
                next_after_device: res.next_after_device,
            })
        })
    }

    fn place_points(
        &self,
        query: penatia_app_http::PlacePointsQuery,
    ) -> std::pin::Pin<
        Box<
            dyn Future<Output = Result<penatia_app_http::PlacePointsResult, LocationServiceError>>
                + Send
                + '_,
        >,
    > {
        Box::pin(async move {
            let store_query = penatia_store::PlacePointsQuery {
                place: match query.place {
                    penatia_app_http::PlaceFilter::Site(s) => penatia_store::PlaceFilter::Site(s),
                    penatia_app_http::PlaceFilter::Room(s, r) => {
                        penatia_store::PlaceFilter::Room(s, r)
                    }
                    penatia_app_http::PlaceFilter::Direct(s) => {
                        penatia_store::PlaceFilter::Direct(s)
                    }
                    penatia_app_http::PlaceFilter::Unassigned => {
                        penatia_store::PlaceFilter::Unassigned
                    }
                },
                capabilities: query.capabilities,
                ratios: query
                    .ratios
                    .into_iter()
                    .map(|r| penatia_store::RatioSpec {
                        numerator: r.numerator,
                        denominator: r.denominator,
                    })
                    .collect(),
                at: query.at,
                max_age_ms: query.max_age_ms,
                after_device: query.after_device,
                caller: match query.caller {
                    penatia_app_http::PlacementCaller::Admin {
                        visible_active_devices,
                    } => penatia_store::PlacementCaller::Admin {
                        visible_active_devices: Some(visible_active_devices),
                    },
                    penatia_app_http::PlacementCaller::Reader {
                        visible_active_devices,
                    } => penatia_store::PlacementCaller::Reader {
                        visible_active_devices,
                    },
                },
                allowed_active_caps: Some(query.allowed_active_caps),
            };
            let res = self
                .0
                .place_points(&store_query)
                .await
                .map_err(map_location_store_error)?;
            Ok(penatia_app_http::PlacePointsResult {
                place: res.place,
                max_age_ms: res.max_age_ms,
                moments: res
                    .moments
                    .into_iter()
                    .map(|m| penatia_app_http::PointMoment {
                        at: m.at,
                        devices: m
                            .devices
                            .into_iter()
                            .map(|d| penatia_app_http::PointMomentDevice {
                                device: d.device,
                                retired: d.retired,
                                inside: d.inside,
                                visit: d.visit.map(|v| penatia_app_http::VisitBounds {
                                    from: v.from,
                                    to: v.to,
                                }),
                                readings: d
                                    .readings
                                    .into_iter()
                                    .map(|r| penatia_app_http::PointReading {
                                        kind: match r.kind {
                                            penatia_store::TelemetrySeriesKind::Capability => {
                                                penatia_app_http::TelemetrySeriesKind::Capability
                                            }
                                            penatia_store::TelemetrySeriesKind::Ratio => {
                                                penatia_app_http::TelemetrySeriesKind::Ratio
                                            }
                                        },
                                        endpoint: r.endpoint,
                                        capability: r.capability,
                                        unit: r.unit,
                                        value: r.value,
                                        sample_at: r.sample_at,
                                        age_ms: r.age_ms,
                                        fresh: r.fresh,
                                        reason: match r.reason {
                                            penatia_store::PointReadingReason::Ok => {
                                                penatia_app_http::PointReadingReason::Ok
                                            }
                                            penatia_store::PointReadingReason::Outside => {
                                                penatia_app_http::PointReadingReason::Outside
                                            }
                                            penatia_store::PointReadingReason::Missing => {
                                                penatia_app_http::PointReadingReason::Missing
                                            }
                                            penatia_store::PointReadingReason::Unknown => {
                                                penatia_app_http::PointReadingReason::Unknown
                                            }
                                            penatia_store::PointReadingReason::Unsupported => {
                                                penatia_app_http::PointReadingReason::Unsupported
                                            }
                                        },
                                    })
                                    .collect(),
                            })
                            .collect(),
                    })
                    .collect(),
                next_after_device: res.next_after_device,
            })
        })
    }

    fn device_measurements(
        &self,
        device: penatia_core::model::DeviceId,
        series: Vec<penatia_core::model::SeriesId>,
        from: penatia_core::model::UnixMillis,
        to: penatia_core::model::UnixMillis,
    ) -> std::pin::Pin<
        Box<
            dyn Future<
                    Output = Result<Vec<penatia_app_http::MeasurementStats>, LocationServiceError>,
                > + Send
                + '_,
        >,
    > {
        Box::pin(async move {
            let stats = self
                .0
                .device_measurement_stats(device, &series, from, to)
                .await
                .map_err(map_location_store_error)?;
            Ok(stats
                .into_iter()
                .map(|s| penatia_app_http::MeasurementStats {
                    series: s.series,
                    first_at: s.first_at,
                    last_at: s.last_at,
                    samples: s.samples,
                })
                .collect())
        })
    }

    fn audit(
        &self,
        limit: u32,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = Result<Vec<LocationAuditEvent>, LocationServiceError>> + Send + '_>,
    > {
        Box::pin(async move {
            let rows = self
                .0
                .location_audit(limit)
                .await
                .map_err(map_location_store_error)?;
            Ok(rows
                .into_iter()
                .map(|e| LocationAuditEvent {
                    seq: e.seq,
                    at: e.at,
                    principal: e.principal,
                    outcome: e.outcome,
                    op: e.op,
                    revision: e.revision,
                    target: e.target.map(|t| LocationAuditTarget {
                        kind: t.kind,
                        id: t.id,
                    }),
                    before: e.before.map(|s| LocationAuditSnapshot {
                        site: s.site.map(|r| LocationAuditRef {
                            id: r.id,
                            name: r.name,
                        }),
                        room: s.room.map(|r| LocationAuditRef {
                            id: r.id,
                            name: r.name,
                        }),
                    }),
                    after: e.after.map(|s| LocationAuditSnapshot {
                        site: s.site.map(|r| LocationAuditRef {
                            id: r.id,
                            name: r.name,
                        }),
                        room: s.room.map(|r| LocationAuditRef {
                            id: r.id,
                            name: r.name,
                        }),
                    }),
                    reason: e.reason,
                })
                .collect())
        })
    }

    fn audit_filtered(
        &self,
        query: penatia_app_http::LocationAuditQuery,
    ) -> std::pin::Pin<
        Box<
            dyn Future<Output = Result<penatia_app_http::LocationAuditPage, LocationServiceError>>
                + Send
                + '_,
        >,
    > {
        Box::pin(async move {
            let store_query = penatia_store::LocationAuditQuery {
                limit: query.limit,
                place: query.place.map(|p| match p {
                    penatia_app_http::PlaceFilter::Site(s) => penatia_store::PlaceFilter::Site(s),
                    penatia_app_http::PlaceFilter::Room(s, r) => {
                        penatia_store::PlaceFilter::Room(s, r)
                    }
                    penatia_app_http::PlaceFilter::Direct(s) => {
                        penatia_store::PlaceFilter::Direct(s)
                    }
                    penatia_app_http::PlaceFilter::Unassigned => {
                        penatia_store::PlaceFilter::Unassigned
                    }
                }),
                before: query.before,
                after: query.after,
            };
            let page = self
                .0
                .location_audit_filtered(&store_query)
                .await
                .map_err(map_location_store_error)?;
            Ok(penatia_app_http::LocationAuditPage {
                events: page
                    .events
                    .into_iter()
                    .map(|e| LocationAuditEvent {
                        seq: e.seq,
                        at: e.at,
                        principal: e.principal,
                        outcome: e.outcome,
                        op: e.op,
                        revision: e.revision,
                        target: e.target.map(|t| LocationAuditTarget {
                            kind: t.kind,
                            id: t.id,
                        }),
                        before: e.before.map(|s| LocationAuditSnapshot {
                            site: s.site.map(|r| LocationAuditRef {
                                id: r.id,
                                name: r.name,
                            }),
                            room: s.room.map(|r| LocationAuditRef {
                                id: r.id,
                                name: r.name,
                            }),
                        }),
                        after: e.after.map(|s| LocationAuditSnapshot {
                            site: s.site.map(|r| LocationAuditRef {
                                id: r.id,
                                name: r.name,
                            }),
                            room: s.room.map(|r| LocationAuditRef {
                                id: r.id,
                                name: r.name,
                            }),
                        }),
                        reason: e.reason,
                    })
                    .collect(),
                next_before: page.next_before,
            })
        })
    }

    fn log_denial(
        &self,
        principal: Principal,
        op: LocationDenialOp,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), LocationServiceError>> + Send + '_>> {
        Box::pin(async move {
            let store_op = match op {
                LocationDenialOp::ChangeLocations => {
                    penatia_store::LocationDenialOp::ChangeLocations
                }
                LocationDenialOp::ReadAudit => penatia_store::LocationDenialOp::ReadAudit,
            };
            self.0
                .log_location_denial(&principal, store_op)
                .await
                .map_err(map_location_store_error)
        })
    }
}

/// Telemetry history for the API, read from the store.
fn history(store: Store) -> History {
    Arc::new(move |query: HistoryQuery| {
        let store = store.clone();
        Box::pin(async move {
            let read = store
                .read_series(
                    query.device,
                    &query.series,
                    query.from,
                    query.to,
                    query.buckets,
                )
                .await
                .map_err(|err| {
                    tracing::warn!(%err, "reading telemetry");
                    err.to_string()
                })?;
            Ok(read
                .into_iter()
                .map(|(series, buckets)| {
                    let buckets = buckets
                        .into_iter()
                        .map(|bucket| HistoryBucket {
                            index: bucket.index,
                            samples: bucket.samples,
                            avg: bucket.avg,
                            min: bucket.min,
                            max: bucket.max,
                        })
                        .collect();
                    (series, buckets)
                })
                .collect())
        })
    })
}

async fn insights_precheck(config: &Config, store: &Store) -> Result<()> {
    if !config.insights.enabled {
        return Ok(());
    }
    let owner_name = config
        .insights
        .owner
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("insights.owner must name one [[principal]] of kind user"))?;

    let matching: Vec<&PrincipalConfig> = config
        .principals
        .iter()
        .filter(|p| matches!(p.kind, PrincipalKind::User) && p.name == owner_name)
        .collect();
    match matching.len() {
        0 => bail!("insights.owner must name one [[principal]] of kind user"),
        1 => {
            if matching[0].grant != GrantLevel::Admin {
                bail!("insights.owner principal must hold the admin grant");
            }
        }
        _ => bail!("insights.owner matches more than one [[principal]]"),
    }

    let _web_pw = env("PENATIA_INSIGHTS_WEB_DB_PASSWORD")
        .map_err(|_| anyhow!("PENATIA_INSIGHTS_WEB_DB_PASSWORD must be set and non-empty"))?;

    let origin = config
        .insights
        .origin
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("insights.origin must be set when insights.enabled is true"))?;
    penatia_app_http::insights::parse_canonical_origin(origin).map_err(|msg| anyhow!("{msg}"))?;

    let existing_rows = store
        .insights_owner_rows(owner_name)
        .await
        .context("checking existing Insights owner rows")?;
    if existing_rows.len() > 1 {
        bail!(
            "more than one active user principal named `{owner_name}` exists in the database; revoke extra rows first"
        );
    }
    Ok(())
}

async fn insights_state(
    insights: &InsightsConfig,
    insights_owner: Option<i64>,
    store: &Store,
    args: &ServeArgs,
    app: App,
) -> Result<Option<penatia_app_http::insights::InsightsState>> {
    if !insights.enabled {
        return Ok(None);
    }
    let owner_name = insights
        .owner
        .as_deref()
        .ok_or_else(|| anyhow!("insights.owner must be set"))?;
    let owner_id = insights_owner
        .ok_or_else(|| anyhow!("insights.owner did not resolve to a principal id"))?;
    let origin = insights
        .origin
        .clone()
        .ok_or_else(|| anyhow!("insights.origin must be set"))?;

    let rows = store
        .insights_owner_rows(owner_name)
        .await
        .context("verifying Insights owner rows after seeding")?;
    if rows != [owner_id] {
        bail!("Insights owner rows changed unexpectedly during startup");
    }
    if !store
        .insights_owner_live(owner_id, None, unix_now())
        .await
        .context("verifying Insights owner grant after seeding")?
    {
        bail!("Insights owner does not hold a live global admin grant");
    }

    let web_password = env("PENATIA_INSIGHTS_WEB_DB_PASSWORD")
        .map_err(|_| anyhow!("PENATIA_INSIGHTS_WEB_DB_PASSWORD must be set and non-empty"))?;
    let opt_env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let db =
        penatia_store::insights::InsightsDb::connect(&penatia_store::insights::InsightsDbConfig {
            owner_url: env("PENATIA_DATABASE_URL")?,
            web_password,
            collector_password: opt_env("PENATIA_INSIGHTS_COLLECTOR_DB_PASSWORD"),
            config_password: opt_env("PENATIA_INSIGHTS_CONFIG_DB_PASSWORD"),
        })
        .await
        .context("connecting Insights database pool")?;

    let private_dir = app.web.as_ref().and_then(|root| {
        root.file_name().map(|name| {
            let mut private_name = name.to_os_string();
            private_name.push("-private");
            root.with_file_name(private_name)
        })
    });

    if !args.listen.ip().is_loopback() && !args.listen.ip().is_unspecified() {
        tracing::warn!(
            listen = %args.listen,
            "Insights is enabled on a non-loopback listener; ensure access is restricted to the TLS terminator for insights.origin"
        );
    }

    Ok(Some(penatia_app_http::insights::InsightsState::new(
        app,
        store.clone(),
        Arc::new(db),
        owner_id,
        origin,
        private_dir,
    )))
}

async fn start(config: &Config, args: &ServeArgs) -> Result<Service> {
    let listen = args.listen;
    let store = connect(&DbConfig {
        owner_url: env("PENATIA_DATABASE_URL")?,
        app_password: env("PENATIA_APP_DB_PASSWORD")?,
        telemetry_password: env("PENATIA_TELEMETRY_DB_PASSWORD")?,
    })
    .await?;
    let partitions = store.ensure_partitions().await?;
    tracing::info!(?partitions, "telemetry partitions ready");

    insights_precheck(config, &store).await?;

    // Principals and grants: the file seeds the database, the database is
    // what the core evaluates.
    let mut insights_owner = None;
    for principal in &config.principals {
        let token = env(&principal.token_env)
            .with_context(|| format!("the token of principal `{}`", principal.name))?;
        let kind = match principal.kind {
            PrincipalKind::User => "user",
            PrincipalKind::Agent => "agent",
        };
        let id = store
            .ensure_principal(kind, &principal.name, &Tokens::digest(&token))
            .await?;
        if config.insights.enabled
            && matches!(principal.kind, PrincipalKind::User)
            && config.insights.owner.as_deref() == Some(principal.name.as_str())
        {
            insights_owner = Some(id);
        }
        let privilege = match principal.grant {
            GrantLevel::View => Privilege::View,
            GrantLevel::Operate => Privilege::Operate,
            GrantLevel::Manage => Privilege::Manage,
            GrantLevel::Admin => Privilege::Admin,
        };
        store.ensure_grant_on_all(id, privilege).await?;
    }
    let mut tokens = Tokens::new();
    for stored in store.principals().await? {
        tokens.insert_sha256(stored.token_sha256, stored.principal);
    }

    // The audit log: written to `app.audit` before the entry counts.
    let handle = Handle::current();
    let writer = {
        let store = store.clone();
        let handle = handle.clone();
        Box::new(move |entry: &_| {
            handle
                .block_on(async {
                    tokio::time::timeout(Duration::from_secs(4), store.append_audit(entry)).await
                })
                .map_err(|_| AuditError("timed out".to_owned()))?
                .map_err(|err| AuditError(err.to_string()))
        })
    };
    let recent = store.recent_audit(1024).await?;
    let mut core = Core::new(MemoryAudit::durable(writer, recent), 4096);
    for grant in store.load_grants().await? {
        core.grants_mut().grant(
            grant.principal,
            grant.scope,
            grant.privilege,
            grant.expires_at,
        );
    }
    let devices = store.load_devices().await?;
    tracing::info!(devices = devices.len(), "registry loaded");
    for device in devices {
        core.restore_device(device)?;
    }
    let core = Arc::new(Mutex::new(core));

    let trusted: Vec<[u8; 32]> = config
        .trusted_keys
        .iter()
        .map(|key| {
            hex::decode(key)
                .ok()
                .and_then(|bytes| bytes.try_into().ok())
                .context("`trusted_keys` entries must be 64 hex digits")
        })
        .collect::<Result<_>>()?;
    let trusted =
        TrustedKeys::from_bytes(&trusted).context("`trusted_keys` holds an invalid key")?;

    let agent_release_keys = match &config.agent_release_keys {
        None => penatia_wire::release::ReleaseKeys::default_trusted()
            .context("built-in agent release keys are invalid")?,
        Some(hexes) => penatia_wire::release::ReleaseKeys::from_hex(
            hexes.iter().map(String::as_str),
        )
        .context("`agent_release_keys` must hold up to 4 distinct 64-hex Ed25519 public keys")?,
    };

    let plugin_runtime = Arc::new(PluginRuntime::new()?);
    let plugins: Plugins = Arc::default();
    let mut catalog = HashMap::new();
    let mut provision = None;
    let mut updates_service: Option<Arc<updates::Updates>> = None;
    for plugin in config.plugins.iter().filter(|p| !p.enrollment_only) {
        if let Some(cfg) = &plugin.session
            && let Some(addr) = cfg.discovery
        {
            if provision.is_some() {
                bail!("only one discovery listener supported");
            }
            let (manifest, _, _) = load_package(&plugin.manifest)?;
            if manifest.plugin.id != provision::BASE
                || plugin.instance.is_some()
                || !plugin.auto_adopt
                || plugin.settings.get("board").map(String::as_str) != Some("sf32")
            {
                bail!("discovery requires the Daikin SF32 auto-adopt template");
            }
            let mut templates = HashMap::from([(manifest.plugin.id.clone(), plugin.clone())]);
            catalog.insert(manifest.plugin.id, manifest.capabilities);
            for extra in config.plugins.iter().filter(|p| p.enrollment_only) {
                let (manifest, _, _) = load_package(&extra.manifest)?;
                if manifest.plugin.id != provision::HOST
                    || extra.instance.is_some()
                    || extra.session.is_some()
                    || !extra.auto_adopt
                    || templates.contains_key(&manifest.plugin.id)
                {
                    bail!("expected a unique host enrollment template");
                }
                let mut template = extra.clone();
                template.session = Some(cfg.clone());
                templates.insert(manifest.plugin.id.clone(), template);
                catalog.insert(manifest.plugin.id, manifest.capabilities);
            }
            if templates.contains_key(provision::HOST) {
                updates_service = Some(Arc::new(updates::Updates::new(
                    store.clone(),
                    handle.clone(),
                    agent_release_keys.clone(),
                )));
            }
            let (claims, pending) = tokio::sync::mpsc::channel(16);
            let handler = Arc::new(move |line, stream| {
                let _ = claims.try_send((line, stream));
            });
            provision = Some(
                provision::Manager::start(
                    provision::Manager {
                        core: core.clone(),
                        store: store.clone(),
                        plugins: plugins.clone(),
                        runtime: plugin_runtime.clone(),
                        trusted: trusted.clone(),
                        templates,
                        hub: session::Hub::bind_with_claims(cfg.bind, Some(handler))?.0,
                        host: env(cfg.host_env.as_deref().context("missing host_env")?)?,
                        port: cfg.bind.port(),
                        known: HashMap::new(),
                        seen: HashMap::new(),
                        updates: updates_service.clone(),
                    },
                    addr,
                    pending,
                )
                .await?,
            );
            continue;
        }
        let (name, running, capabilities) = start_plugin(
            plugin,
            &trusted,
            &plugin_runtime,
            &core,
            &store,
            &handle,
            None,
        )
        .await?;
        catalog.insert(name.clone(), capabilities);
        plugins
            .lock()
            .map_err(|_| anyhow!("the plugin table is poisoned"))?
            .insert(name, running);
    }

    if provision.is_none() && config.plugins.iter().any(|p| p.enrollment_only) {
        bail!("enrollment templates require a discovery listener");
    }
    tokio::spawn(telemetry_writer(core.clone(), store.clone()));

    let app = App {
        core: core.clone(),
        tokens: Arc::new(tokens),
        catalog: Arc::new(catalog),
        provision,
        dispatch: Some(dispatcher(core.clone(), plugins.clone())),
        history: Some(history(store.clone())),
        locations: Some(Arc::new(StoreLocations(store.clone()))),
        updates: updates_service.map(|u| u as Arc<dyn AgentUpdatesService>),
        web: web_dir(args),
    };
    let listener = tokio::net::TcpListener::bind(listen).await?;
    tracing::info!(%listen, "HTTP API listening");
    let insights =
        insights_state(&config.insights, insights_owner, &store, args, app.clone()).await?;
    let mut http_router = penatia_app_http::router(app);
    if let Some(state) = insights {
        http_router = http_router.merge(penatia_app_http::insights::router(state));
    }
    let http = tokio::spawn(penatia_app_http::serve_router(
        listener,
        http_router,
        shutdown_signal(),
    ));
    Ok(Service {
        core,
        store,
        plugins,
        http,
    })
}

/// Deliver an audited command to the runner of the plugin that owns the
/// device, or fail it at once if that plugin is not there.
fn dispatcher(core: Arc<Mutex<Core>>, plugins: Plugins) -> Dispatch {
    Arc::new(move |ticket| {
        let now = unix_now();
        let Ok(mut core) = core.lock() else { return };
        let Ok(plugins) = plugins.lock() else { return };
        match plugins.get(&ticket.plugin) {
            Some(plugin) => {
                // An expired command is finished (and audited) by the core.
                if core.begin_delivery(ticket.command, now).is_ok() {
                    plugin.command(bridge::command(&ticket, now));
                }
            }
            None => {
                let reason = format!("plugin `{}` is not running", ticket.plugin);
                let _ = core.complete(ticket.command, Some(reason), now);
            }
        }
    })
}

async fn start_plugin(
    plugin: &PluginConfig,
    trusted: &TrustedKeys,
    runtime: &Arc<PluginRuntime>,
    core: &Arc<Mutex<Core>>,
    store: &Store,
    handle: &Handle,
    binding: Option<(session::Listener, String)>,
) -> Result<(
    String,
    PluginHandle,
    HashMap<String, penatia_core::model::CapabilityInfo>,
)> {
    let (mut manifest, manifest_json, wasm) = load_package(&plugin.manifest)?;
    let name = plugin
        .instance
        .clone()
        .unwrap_or_else(|| manifest.plugin.id.clone());
    match &plugin.signature {
        Some(path) => {
            let signature =
                std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
            artifact::verify(&wasm, &manifest, &signature, trusted)
                .with_context(|| format!("plugin `{name}`"))?;
        }
        None if plugin.allow_unsigned => {
            artifact::check_format(&wasm)?;
            let digest = artifact::sha256_hex(&wasm);
            match manifest.plugin.sha256.as_deref() {
                Some(expected) if expected.eq_ignore_ascii_case(&digest) => {}
                _ => bail!("plugin `{name}`: the component does not match the manifest's sha256"),
            }
            tracing::warn!(plugin = %name, "running an UNSIGNED component (allow_unsigned)");
        }
        None => bail!("plugin `{name}` has no `signature`; set one, or `allow_unsigned = true`"),
    }
    if let Some(serial) = &plugin.serial {
        manifest.permissions.serial.clone_from(serial);
    }
    let sha256 = artifact::sha256_hex(&wasm);
    store
        .upsert_plugin(&name, &manifest.plugin.version, &sha256, &manifest_json)
        .await?;
    let component = runtime.compile(&wasm)?;
    tracing::info!(plugin = %name, version = %manifest.plugin.version, serial = ?manifest.permissions.serial, "plugin loaded");

    let kv = {
        let (store, handle, name) = (store.clone(), handle.clone(), name.clone());
        Box::new(move || {
            Box::new(PgKv {
                store: store.clone(),
                handle: handle.clone(),
                plugin: name.clone(),
            }) as Box<dyn KvStore>
        })
    };
    let sink = Persisting {
        display_name: binding.as_ref().map(|(_, name)| name.clone()),
        inner: CoreSink::new(core.clone(), name.clone(), plugin.auto_adopt),
        core: core.clone(),
        store: store.clone(),
        handle: handle.clone(),
        plugin: name.clone(),
    };
    // Bind at startup so a missing key, conflicting grant or occupied port
    // fails configuration, not a guest call. The key stays outside Wasm.
    let session = if let Some(cfg) = &plugin.session {
        if manifest.permissions.serial != [session::ENDPOINT]
            || plugin.settings.get("port").map(String::as_str) != Some(session::ENDPOINT)
        {
            bail!("device session requires the exclusive session://device grant and port");
        }
        let listener = if let Some((listener, _)) = binding {
            listener
        } else {
            let (hub, _) = session::Hub::bind(cfg.bind)?;
            hub.register("legacy", env(&cfg.key_env)?)?
        };
        tracing::info!(plugin = %name, address = %cfg.bind, "listening for device");
        Some(listener)
    } else {
        None
    };
    let capabilities = std::mem::take(&mut manifest.capabilities);
    let running = runner::spawn(
        runtime.clone(),
        component,
        RunnerConfig {
            instance: name.clone(),
            manifest,
            settings: plugin.settings.clone().into_iter().collect(),
            serial: Box::new(move || match &session {
                Some(listener) => Box::new(listener.clone()),
                None => Box::new(SystemSerial),
            }),
            kv,
            restart: RestartPolicy::default(),
        },
        Box::new(sink),
    )?;
    Ok((name, running, capabilities))
}

/// The manifest, the manifest as JSON (for `app.plugins.manifest`), and the
/// component.
fn load_package(manifest_path: &Path) -> Result<(Manifest, String, Vec<u8>)> {
    let text = std::fs::read_to_string(manifest_path)
        .with_context(|| format!("reading {}", manifest_path.display()))?;
    let manifest = Manifest::parse(&text)?;
    let as_json = serde_json::to_string(&toml::from_str::<toml::Value>(&text)?)?;
    let wasm_path = manifest_path.with_file_name(&manifest.plugin.wasm);
    let wasm =
        std::fs::read(&wasm_path).with_context(|| format!("reading {}", wasm_path.display()))?;
    Ok((manifest, as_json, wasm))
}

/// The core sink, plus write-through of what has to survive a restart: the
/// devices the plugin declared and the plugin's state.
struct Persisting {
    display_name: Option<String>,
    inner: CoreSink,
    core: Arc<Mutex<Core>>,
    store: Store,
    handle: Handle,
    plugin: String,
}

impl Sink for Persisting {
    fn declared(&mut self, devices: &[DeviceDecl]) {
        if let Some(name) = &self.display_name {
            let mut named = devices.to_vec();
            for decl in &mut named {
                decl.name.clone_from(name);
            }
            self.inner.declared(&named);
        } else {
            self.inner.declared(devices);
        }
        let declared: Vec<_> = match self.core.lock() {
            Ok(core) => core
                .registry()
                .devices()
                .filter(|device| device.plugin == self.plugin)
                .cloned()
                .collect(),
            Err(_) => return,
        };
        for device in declared {
            if let Err(err) = self.handle.block_on(self.store.save_device(&device)) {
                tracing::error!(plugin = %self.plugin, %err, "storing a device");
            }
        }
    }

    fn applied(&mut self, effects: &[Effect], observations: &[Observation]) {
        self.inner.applied(effects, observations);
    }

    fn command_finished(&mut self, id: u64, failure: Option<String>) {
        self.inner.command_finished(id, failure);
    }

    fn status(&mut self, status: &Status) {
        self.inner.status(status);
        let state = match status {
            Status::Running => "running",
            Status::Failed { reason, restart_in } => {
                tracing::warn!(plugin = %self.plugin, %reason, ?restart_in, "plugin failed");
                "failed"
            }
            Status::Disabled { .. } => "disabled",
            Status::Stopped => "installed",
        };
        tracing::info!(plugin = %self.plugin, state, "plugin");
        let stored = self
            .handle
            .block_on(self.store.set_plugin_state(&self.plugin, state));
        if let Err(err) = stored {
            tracing::error!(plugin = %self.plugin, %err, "storing the plugin state");
        }
    }
}

/// `host.kv` on `app.plugin_kv`, namespaced by the plugin's installed name.
/// Called on the plugin's runner thread, never on the async runtime.
struct PgKv {
    store: Store,
    handle: Handle,
    plugin: String,
}

fn kv_error(err: impl std::fmt::Display) -> IoError {
    IoError::Io(err.to_string())
}

impl KvStore for PgKv {
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, IoError> {
        self.handle
            .block_on(self.store.kv_get(&self.plugin, key))
            .map_err(kv_error)
    }

    fn set(&mut self, key: &str, value: Vec<u8>) -> Result<(), IoError> {
        self.handle
            .block_on(self.store.kv_set(&self.plugin, key, &value))
            .map_err(kv_error)
    }

    fn delete(&mut self, key: &str) -> Result<(), IoError> {
        self.handle
            .block_on(self.store.kv_delete(&self.plugin, key))
            .map_err(kv_error)
    }
}

fn drain(core: &Arc<Mutex<Core>>) -> Vec<Sample> {
    core.lock()
        .map(|mut core| core.telemetry_mut().drain(5_000))
        .unwrap_or_default()
}

async fn flush_telemetry(core: &Arc<Mutex<Core>>, store: &Store) {
    let batch = drain(core);
    if let Err(err) = store.write_samples(&batch).await {
        // Telemetry is the store that may lose a batch (DR-0009).
        tracing::warn!(%err, lost = batch.len(), "telemetry batch not written");
    }
}

/// Drain the core's telemetry buffer once a second, and keep tomorrow's
/// partition in place.
async fn telemetry_writer(core: Arc<Mutex<Core>>, store: Store) {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut ticks = 0u64;
    loop {
        tick.tick().await;
        ticks += 1;
        if ticks.is_multiple_of(3_600)
            && let Err(err) = store.ensure_partitions().await
        {
            tracing::warn!(%err, "creating telemetry partitions");
        }
        flush_telemetry(&core, &store).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shipped_compose_configuration_parses() {
        let config = parse_config(include_str!("../../../deploy/penatia.toml")).unwrap();
        assert_eq!(config.principals.len(), 1);
        assert_eq!(config.principals[0].grant, GrantLevel::Admin);
        let plugin = &config.plugins[0];
        assert!(plugin.allow_unsigned && plugin.auto_adopt);
        // The owner's grant and the plugin's setting name the same endpoint.
        assert_eq!(
            plugin.serial.as_deref(),
            Some(&[plugin.settings["port"].clone()][..])
        );
    }

    #[test]
    fn an_unknown_key_is_an_error_not_a_silent_default() {
        assert!(
            parse_config("[[plugin]]\nmanifest = \"p.toml\"\nallow_unsinged = true\n").is_err()
        );
    }

    #[test]
    fn insights_config_defaults_to_disabled_and_rejects_unknown_keys() {
        let cfg = parse_config("").unwrap();
        assert!(!cfg.insights.enabled);
        assert!(cfg.insights.owner.is_none());
        assert!(cfg.insights.origin.is_none());

        assert!(parse_config("[insights]\nenabled = true\nextra = 1\n").is_err());
    }

    /// The guide's example, the commented block of the shipped configuration and the
    /// Compose file belong together: uncommenting the block must be enough.
    #[test]
    fn insights_example_starts_from_the_shipped_files() {
        let shipped = include_str!("../../../deploy/penatia.toml");
        let guide = include_str!("../../../docs/insights.md");
        let (_, rest) = guide.split_once("```toml\n[insights]").unwrap();
        let (example, _) = rest.split_once("```").unwrap();
        let example = format!("[insights]{example}");

        let (kept, block) = shipped.split_once("# [insights]").unwrap();
        let block = format!("\n# [insights]{block}").replace("\n# ", "\n");
        for (what, insights) in [("the guide", &example), ("the shipped block", &block)] {
            let config = parse_config(&format!("{kept}{insights}")).unwrap();
            assert!(config.insights.enabled, "{what}");
            let owner = config.insights.owner.as_deref().unwrap();
            assert_eq!(owner, config.principals[0].name, "{what}");
            // The port that Compose publishes unless PENATIA_HTTP_PORT says otherwise.
            let origin = config.insights.origin.as_deref();
            assert_eq!(origin, Some("http://127.0.0.1:18080"), "{what}");
        }

        let compose = include_str!("../../../compose.yaml");
        assert!(compose.contains("127.0.0.1:${PENATIA_HTTP_PORT:-18080}:8080"));
        assert!(
            compose.contains(
                "PENATIA_INSIGHTS_WEB_DB_PASSWORD: ${PENATIA_INSIGHTS_WEB_DB_PASSWORD:-}"
            )
        );
    }

    /// The guide's way to empty the queue ends in every case. `psql` and `curl` are
    /// replaced: each reads its next answer from a file, whose last line repeats.
    #[cfg(unix)]
    #[test]
    fn insights_queue_procedure_always_ends() {
        use std::os::unix::fs::PermissionsExt;

        let guide = include_str!("../../../docs/insights.md");
        let (_, rest) = guide.split_once("```bash\ndrain_queue() (").unwrap();
        let (block, _) = rest.split_once("```").unwrap();
        let block = format!("drain_queue() ({block}");
        let row = r#"7 {"expected_version" : 3, "note" : "a \"b\""}"#;

        // Queue lengths, the row to write to, answers, whether it succeeds, requests.
        for (what, queue, row, answers, ends_well, requests) in [
            ("nothing queued", "0", row, "200", true, 0),
            ("drained", "9\n5\n0", row, "200", true, 2),
            ("busy at first", "9\n9\n9\n0", row, "503\n409\n200", true, 3),
            ("no transaction", "1", "", "200", false, 0),
            ("no progress", "9", row, "200", false, 20),
            ("always busy", "9", row, "503", false, 20),
            ("wrong address", "9", row, "404", false, 1),
            ("no gateway", "9", row, "000", false, 1),
            ("no database", "", row, "200", false, 0),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let file = |name: &str, text: &str| {
                let path = dir.path().join(name);
                std::fs::write(&path, text).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            };
            file("queue", &format!("{queue}\n"));
            file("row", &format!("{row}\n"));
            file("answers", &format!("{answers}\n"));
            file("log", "");
            file(
                "next",
                "#!/bin/sh\nhead -n 1 \"$1\"\nif [ $(wc -l <\"$1\") -gt 1 ]; then sed -i 1d \"$1\"; fi\n",
            );
            file(
                "psql",
                "#!/bin/sh\ncd \"$STUBS\"\ncase \"$*\" in\n*merchant_queue*) [ -n \"$(cat queue)\" ] && ./next queue ;;\n*) cat row ;;\nesac\n",
            );
            file(
                "curl",
                "#!/bin/sh\ncd \"$STUBS\"\necho \"$*\" >>log\n./next answers\n",
            );
            file("sleep", "#!/bin/sh\n");
            let path = std::env::var("PATH").unwrap();
            let done = std::process::Command::new("timeout")
                .args(["60", "bash", "-c", &block])
                .env("PATH", format!("{}:{path}", dir.path().display()))
                .env("STUBS", dir.path())
                .env("PENATIA_DATABASE_URL", "x")
                .env("PENATIA_OWNER_TOKEN", "t")
                .output()
                .unwrap();
            assert_ne!(done.status.code(), Some(124), "{what}: does not end");
            assert_eq!(done.status.success(), ends_well, "{what}: {done:?}");
            let log = std::fs::read_to_string(dir.path().join("log")).unwrap();
            assert_eq!(log.lines().count(), requests, "{what}: {log}");
            for request in log.lines() {
                assert!(
                    request.contains(r#"{"expected_version" : 3, "note" : "a \"b\""}"#)
                        && request.ends_with(
                            "http://127.0.0.1:18080/api/v1/insights/ledger/transactions/7"
                        ),
                    "{what}: {request}"
                );
            }
        }
    }

    #[test]
    fn insights_origin_validation_matches_contract() {
        use penatia_app_http::insights::parse_canonical_origin;

        for ok in [
            "http://127.0.0.1:18080",
            "http://localhost:8080",
            "http://localhost",
            "http://[::1]:18080",
            "https://penatia.example.com",
            "https://penatia.example.com:8443",
        ] {
            assert!(parse_canonical_origin(ok).is_ok(), "should accept {ok}");
        }
        for bad in [
            "",
            "http://192.168.1.10:8080",
            "http://penatia.example.com",
            "http://localhost:80",
            "https://penatia.example.com:443",
            "https://Penatia.Example.Com",
            "https://penatia.example.com/",
            "https://penatia.example.com?a=1",
            "https://penatia.example.com#x",
            "https://user@penatia.example.com",
            "ftp://localhost:8080",
        ] {
            assert!(parse_canonical_origin(bad).is_err(), "should reject {bad}");
        }
    }
}
