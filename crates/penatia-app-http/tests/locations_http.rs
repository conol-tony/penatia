//! HTTP contract, authorization matrix, timeout/stall, and byte-preservation
//! tests for Penatia #3 (P5, P6, A4, A6, A7, A9).

use std::collections::{BTreeMap, VecDeque};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use http_body_util::BodyExt;
use penatia_app_http::{
    App, Dispatch, History, HistoryBucket, HistoryQuery, LocationAuditEvent, LocationAuditPage,
    LocationAuditQuery, LocationAuditRef, LocationAuditSnapshot, LocationAuditTarget,
    LocationDenialOp, LocationMutation, LocationServiceError, LocationSnapshot, LocationsService,
    MeasurementStats, MovedDevice, PlaceBucketDevice, PlaceBucketsQuery, PlaceBucketsResult,
    PlaceFilter, PlaceManyMutation, PlacePointsQuery, PlacePointsResult, PlacementsQuery,
    PlacementsResult, PointMoment, PointMomentDevice, PointReading, PointReadingReason,
    TelemetrySeriesKind, Tokens, UnknownBounds, VisitBounds, router, serve,
};
use penatia_core::Core;
use penatia_core::grants::Scope;
use penatia_core::locations::{
    Catalog, LocationChange, LocationDelta, LocationError, LocationName, PlaceEntry, Placement,
    PlanOutcome, Room, RoomId, Site, SiteId, plan_change, plan_place_many,
};
use penatia_core::model::{
    Access, CapabilityId, CapabilitySchema, DeviceId, Fidelity, Principal, Privilege, SeriesId,
    UnixMillis, Value, ValueType,
};
use penatia_core::registry::{DeviceSpec, EndpointSpec};
use serde_json::{Value as Json_, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tower::ServiceExt;

const SETPOINT: CapabilityId = CapabilityId::matter(0x0201, 0x0011);
const TEMPERATURE: CapabilityId = CapabilityId::matter(0x0402, 0x0000);

fn schema(id: CapabilityId, access: Access, fidelity: Fidelity) -> CapabilitySchema {
    CapabilitySchema {
        id,
        value_type: ValueType::Float,
        access,
        unit: Some("°C".into()),
        min: None,
        max: None,
        fidelity,
    }
}

/// Pure in-memory `LocationsService` faithfully mirroring the store semantics
/// (with fault injection hooks for unavailable, denial failure, pending registration, and stalls).
#[derive(Default)]
struct MemoryLocationsState {
    revision: i64,
    next_site_id: i64,
    next_room_id: i64,
    next_seq: i64,
    catalog: Catalog,
    events: Vec<LocationAuditEvent>,
    fail_all: bool,
    fail_denial: bool,
    denial_delay: Option<Duration>,
    op_delay: Option<Duration>,
    stall: Option<Arc<Notify>>,
    entered_stall: Option<Arc<Notify>>,
    stalls: VecDeque<(Arc<Notify>, Arc<Notify>)>,
    /// Devices in `Core` that have NOT yet been durably written to `app.devices`.
    pending_devices: Vec<DeviceId>,
    /// Optional canned results for C1/C2/C3 HTTP contract & authorization tests.
    canned_placements: Option<Result<PlacementsResult, LocationServiceError>>,
    canned_buckets: Option<Result<PlaceBucketsResult, LocationServiceError>>,
    canned_points: Option<Result<PlacePointsResult, LocationServiceError>>,
    paged_bucket_devices: Option<Vec<PlaceBucketDevice>>,
    paged_point_devices: Option<Vec<PointMomentDevice>>,
    reader_canned_placements: Option<Result<PlacementsResult, LocationServiceError>>,
    reader_canned_buckets: Option<Result<PlaceBucketsResult, LocationServiceError>>,
    reader_canned_points: Option<Result<PlacePointsResult, LocationServiceError>>,
    canned_measurements: Option<Result<Vec<MeasurementStats>, LocationServiceError>>,
    last_placements_query: Option<PlacementsQuery>,
    last_buckets_query: Option<PlaceBucketsQuery>,
    last_points_query: Option<PlacePointsQuery>,
    last_audit_query: Option<LocationAuditQuery>,
}

#[derive(Clone)]
struct MemoryLocations(Arc<Mutex<MemoryLocationsState>>);

impl MemoryLocations {
    fn new(durable_devices: &[DeviceId]) -> Self {
        let mut st = MemoryLocationsState {
            next_site_id: 1,
            next_room_id: 1,
            next_seq: 1,
            ..Default::default()
        };
        for &d in durable_devices {
            st.catalog.placements.insert(d, Placement::Unassigned);
        }
        Self(Arc::new(Mutex::new(st)))
    }

    fn events(&self) -> Vec<LocationAuditEvent> {
        self.0.lock().unwrap().events.clone()
    }
}

fn principal_text(p: &Principal) -> String {
    match p {
        Principal::User(id) => format!("user:{id}"),
        Principal::Agent(id) => format!("agent:{id}"),
        Principal::Integration(s) => format!("integration:{s}"),
    }
}

fn map_err(err: LocationError) -> LocationServiceError {
    match err {
        LocationError::InvalidName => LocationServiceError::InvalidName,
        LocationError::NotFound(m) => LocationServiceError::NotFound(m.to_owned()),
        LocationError::DuplicateName(m) => LocationServiceError::DuplicateName(m.to_owned()),
        LocationError::Limit(m) => LocationServiceError::Limit(m.to_owned()),
        LocationError::NotEmpty {
            device_count,
            room_count,
        } => LocationServiceError::NotEmpty {
            device_count,
            room_count,
        },
        LocationError::RoomNotInSite => LocationServiceError::RoomNotInSite,
        LocationError::InvalidBatch(m) => LocationServiceError::InvalidBatch(m.to_owned()),
    }
}

impl LocationsService for MemoryLocations {
    fn snapshot(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<LocationSnapshot, LocationServiceError>> + Send + '_>>
    {
        Box::pin(async move {
            let (delay, stall, entered) = {
                let st = self.0.lock().unwrap();
                (st.op_delay, st.stall.clone(), st.entered_stall.clone())
            };
            if let Some(d) = delay {
                tokio::time::sleep(d).await;
            }
            if let Some(n) = stall {
                let waiter = n.notified();
                if let Some(e) = entered {
                    e.notify_one();
                }
                waiter.await;
            }
            let st = self.0.lock().unwrap();
            if st.fail_all {
                return Err(LocationServiceError::Unavailable);
            }
            Ok(LocationSnapshot {
                revision: st.revision,
                catalog: st.catalog.clone(),
            })
        })
    }

    fn apply(
        &self,
        principal: Principal,
        expected_revision: i64,
        change: LocationChange,
    ) -> Pin<Box<dyn Future<Output = Result<LocationMutation, LocationServiceError>> + Send + '_>>
    {
        Box::pin(async move {
            let (delay, stall, entered) = {
                let st = self.0.lock().unwrap();
                (st.op_delay, st.stall.clone(), st.entered_stall.clone())
            };
            if let Some(d) = delay {
                tokio::time::sleep(d).await;
            }
            if let Some(n) = stall {
                let waiter = n.notified();
                if let Some(e) = entered {
                    e.notify_one();
                }
                waiter.await;
            }
            let mut st = self.0.lock().unwrap();
            if st.fail_all {
                return Err(LocationServiceError::Unavailable);
            }
            if expected_revision != st.revision {
                return Err(LocationServiceError::StaleRevision);
            }
            if let LocationChange::Place { device_id, .. } = &change
                && st.pending_devices.contains(device_id)
            {
                return Err(LocationServiceError::RegistrationPending);
            }
            let delta = match plan_change(&st.catalog, &change).map_err(map_err)? {
                PlanOutcome::NoOp { id } => {
                    return Ok(LocationMutation {
                        revision: st.revision,
                        changed: false,
                        id,
                    });
                }
                PlanOutcome::Apply(d) => d,
            };
            let next_rev = st.revision + 1;
            let seq = st.next_seq;
            st.next_seq += 1;

            let site_snap = |id: SiteId, name: &LocationName| LocationAuditSnapshot {
                site: Some(LocationAuditRef {
                    id: id.0,
                    name: name.as_str().to_owned(),
                }),
                room: None,
            };
            let room_snap =
                |sid: SiteId, sname: &LocationName, rid: RoomId, rname: &LocationName| {
                    LocationAuditSnapshot {
                        site: Some(LocationAuditRef {
                            id: sid.0,
                            name: sname.as_str().to_owned(),
                        }),
                        room: Some(LocationAuditRef {
                            id: rid.0,
                            name: rname.as_str().to_owned(),
                        }),
                    }
                };
            let place_snap = |cat: &Catalog, p: Placement| match p {
                Placement::Unassigned => LocationAuditSnapshot {
                    site: None,
                    room: None,
                },
                Placement::Site(sid) => site_snap(sid, &cat.sites[&sid].name),
                Placement::Room(sid, rid) => {
                    room_snap(sid, &cat.sites[&sid].name, rid, &cat.rooms[&rid].name)
                }
            };

            let (op, kind, id, before, after) = match delta {
                LocationDelta::CreateSite { name } => {
                    let id = SiteId(st.next_site_id);
                    st.next_site_id += 1;
                    st.catalog.sites.insert(
                        id,
                        Site {
                            id,
                            name: name.clone(),
                        },
                    );
                    (
                        "create_site",
                        "site",
                        id.0,
                        None,
                        Some(site_snap(id, &name)),
                    )
                }
                LocationDelta::RenameSite {
                    site_id,
                    before,
                    after,
                } => {
                    st.catalog.sites.get_mut(&site_id).unwrap().name = after.clone();
                    (
                        "rename_site",
                        "site",
                        site_id.0,
                        Some(site_snap(site_id, &before)),
                        Some(site_snap(site_id, &after)),
                    )
                }
                LocationDelta::DeleteSite { site_id, before } => {
                    st.catalog.sites.remove(&site_id);
                    (
                        "delete_site",
                        "site",
                        site_id.0,
                        Some(site_snap(site_id, &before)),
                        None,
                    )
                }
                LocationDelta::CreateRoom {
                    site_id,
                    site_name,
                    name,
                } => {
                    let id = RoomId(st.next_room_id);
                    st.next_room_id += 1;
                    st.catalog.rooms.insert(
                        id,
                        Room {
                            id,
                            site_id,
                            name: name.clone(),
                        },
                    );
                    (
                        "create_room",
                        "room",
                        id.0,
                        None,
                        Some(room_snap(site_id, &site_name, id, &name)),
                    )
                }
                LocationDelta::RenameRoom {
                    room_id,
                    site_id,
                    site_name,
                    before,
                    after,
                } => {
                    st.catalog.rooms.get_mut(&room_id).unwrap().name = after.clone();
                    (
                        "rename_room",
                        "room",
                        room_id.0,
                        Some(room_snap(site_id, &site_name, room_id, &before)),
                        Some(room_snap(site_id, &site_name, room_id, &after)),
                    )
                }
                LocationDelta::DeleteRoom {
                    room_id,
                    site_id,
                    site_name,
                    before,
                } => {
                    st.catalog.rooms.remove(&room_id);
                    (
                        "delete_room",
                        "room",
                        room_id.0,
                        Some(room_snap(site_id, &site_name, room_id, &before)),
                        None,
                    )
                }
                LocationDelta::Place {
                    device_id,
                    before,
                    after,
                } => {
                    let bsnap = place_snap(&st.catalog, before);
                    let asnap = place_snap(&st.catalog, after);
                    st.catalog.placements.insert(device_id, after);
                    ("place", "device", device_id.0, Some(bsnap), Some(asnap))
                }
                LocationDelta::PlaceMany(_) => unreachable!("use place_many"),
            };

            st.revision = next_rev;
            st.events.push(LocationAuditEvent {
                seq,
                at: 1_800_000_000_000 + seq,
                principal: principal_text(&principal),
                outcome: "changed".into(),
                op: op.into(),
                revision: Some(next_rev),
                target: Some(LocationAuditTarget {
                    kind: kind.into(),
                    id,
                }),
                before,
                after,
                reason: None,
            });
            Ok(LocationMutation {
                revision: next_rev,
                changed: true,
                id,
            })
        })
    }

    fn place_many(
        &self,
        principal: Principal,
        expected_revision: i64,
        placements: Vec<PlaceEntry>,
    ) -> Pin<Box<dyn Future<Output = Result<PlaceManyMutation, LocationServiceError>> + Send + '_>>
    {
        Box::pin(async move {
            let (delay, stall, entered) = {
                let st = self.0.lock().unwrap();
                (st.op_delay, st.stall.clone(), st.entered_stall.clone())
            };
            if let Some(d) = delay {
                tokio::time::sleep(d).await;
            }
            if let Some(n) = stall {
                let waiter = n.notified();
                if let Some(e) = entered {
                    e.notify_one();
                }
                waiter.await;
            }
            let mut st = self.0.lock().unwrap();
            if st.fail_all {
                return Err(LocationServiceError::Unavailable);
            }
            if expected_revision != st.revision {
                return Err(LocationServiceError::StaleRevision);
            }
            for e in &placements {
                if st.pending_devices.contains(&e.device_id) {
                    return Err(LocationServiceError::RegistrationPending);
                }
            }
            let plan = plan_place_many(&st.catalog, &placements).map_err(map_err)?;
            if plan.moved.is_empty() {
                return Ok(PlaceManyMutation {
                    revision: st.revision,
                    changed: false,
                    id: plan.id,
                    moved: Vec::new(),
                    unchanged: plan.unchanged,
                });
            }
            let site_snap = |id: SiteId, name: &LocationName| LocationAuditSnapshot {
                site: Some(LocationAuditRef {
                    id: id.0,
                    name: name.as_str().to_owned(),
                }),
                room: None,
            };
            let room_snap =
                |sid: SiteId, sname: &LocationName, rid: RoomId, rname: &LocationName| {
                    LocationAuditSnapshot {
                        site: Some(LocationAuditRef {
                            id: sid.0,
                            name: sname.as_str().to_owned(),
                        }),
                        room: Some(LocationAuditRef {
                            id: rid.0,
                            name: rname.as_str().to_owned(),
                        }),
                    }
                };
            let place_snap = |cat: &Catalog, p: Placement| match p {
                Placement::Unassigned => LocationAuditSnapshot {
                    site: None,
                    room: None,
                },
                Placement::Site(sid) => site_snap(sid, &cat.sites[&sid].name),
                Placement::Room(sid, rid) => {
                    room_snap(sid, &cat.sites[&sid].name, rid, &cat.rooms[&rid].name)
                }
            };
            let mut moved = Vec::new();
            let batch_at = 1_800_000_000_000 + st.next_seq;
            for delta in &plan.moved {
                st.revision += 1;
                let rev = st.revision;
                let seq = st.next_seq;
                st.next_seq += 1;
                let bsnap = place_snap(&st.catalog, delta.before);
                let asnap = place_snap(&st.catalog, delta.after);
                st.catalog.placements.insert(delta.device_id, delta.after);
                st.events.push(LocationAuditEvent {
                    seq,
                    at: batch_at,
                    principal: principal_text(&principal),
                    outcome: "changed".into(),
                    op: "place".into(),
                    revision: Some(rev),
                    target: Some(LocationAuditTarget {
                        kind: "device".into(),
                        id: delta.device_id.0,
                    }),
                    before: Some(bsnap),
                    after: Some(asnap),
                    reason: None,
                });
                moved.push(MovedDevice {
                    device_id: delta.device_id,
                    from: delta.before,
                });
            }
            Ok(PlaceManyMutation {
                revision: st.revision,
                changed: true,
                id: plan.id,
                moved,
                unchanged: plan.unchanged,
            })
        })
    }

    fn placements(
        &self,
        query: PlacementsQuery,
    ) -> Pin<Box<dyn Future<Output = Result<PlacementsResult, LocationServiceError>> + Send + '_>>
    {
        Box::pin(async move {
            let (delay, stall, entered) = {
                let mut st = self.0.lock().unwrap();
                if let Some((s, e)) = st.stalls.pop_front() {
                    (st.op_delay, Some(s), Some(e))
                } else {
                    (st.op_delay, st.stall.take(), st.entered_stall.take())
                }
            };
            if let Some(d) = delay {
                tokio::time::sleep(d).await;
            }
            if let Some(n) = stall {
                let waiter = n.notified();
                if let Some(e) = entered {
                    e.notify_one();
                }
                waiter.await;
            }
            let mut st = self.0.lock().unwrap();
            if st.fail_all {
                return Err(LocationServiceError::Unavailable);
            }
            let is_reader = matches!(
                query.caller,
                penatia_app_http::PlacementCaller::Reader { .. }
            );
            st.last_placements_query = Some(query.clone());
            if is_reader && let Some(res) = &st.reader_canned_placements {
                return res.clone();
            }
            if let Some(res) = &st.canned_placements {
                return res.clone();
            }
            Ok(PlacementsResult {
                known_since: 1_798_000_000_000,
                from: query.from.unwrap_or(1_798_000_000_000),
                to: query.to.unwrap_or(query.now),
                spans: Vec::new(),
                place: None,
                truncated: false,
            })
        })
    }

    fn place_buckets(
        &self,
        query: PlaceBucketsQuery,
    ) -> Pin<Box<dyn Future<Output = Result<PlaceBucketsResult, LocationServiceError>> + Send + '_>>
    {
        Box::pin(async move {
            let (delay, stall, entered) = {
                let mut st = self.0.lock().unwrap();
                if let Some((s, e)) = st.stalls.pop_front() {
                    (st.op_delay, Some(s), Some(e))
                } else {
                    (st.op_delay, st.stall.take(), st.entered_stall.take())
                }
            };
            if let Some(d) = delay {
                tokio::time::sleep(d).await;
            }
            if let Some(n) = stall {
                let waiter = n.notified();
                if let Some(e) = entered {
                    e.notify_one();
                }
                waiter.await;
            }
            let mut st = self.0.lock().unwrap();
            if st.fail_all {
                return Err(LocationServiceError::Unavailable);
            }
            let is_reader = matches!(
                query.caller,
                penatia_app_http::PlacementCaller::Reader { .. }
            );
            st.last_buckets_query = Some(query.clone());
            if is_reader && let Some(res) = &st.reader_canned_buckets {
                return res.clone();
            }
            if let Some(all) = &st.paged_bucket_devices {
                let after = query.after_device.map_or(0, |d| d.0);
                let mut matched: Vec<PlaceBucketDevice> = all
                    .iter()
                    .filter(|d| d.device.0 > after)
                    .take(65)
                    .cloned()
                    .collect();
                let next_after_device = if matched.len() > 64 {
                    matched.truncate(64);
                    matched.last().map(|d| d.device)
                } else {
                    None
                };
                #[allow(clippy::cast_precision_loss)]
                let bucket_ms = (query.to - query.from) as f64 / f64::from(query.buckets);
                return Ok(PlaceBucketsResult {
                    place: query.place.canonical_string(),
                    from: query.from,
                    to: query.to,
                    bucket_ms,
                    devices: matched,
                    next_after_device,
                });
            }
            if let Some(res) = &st.canned_buckets {
                return res.clone();
            }
            #[allow(clippy::cast_precision_loss)]
            let bucket_ms = (query.to - query.from) as f64 / f64::from(query.buckets);
            Ok(PlaceBucketsResult {
                place: query.place.canonical_string(),
                from: query.from,
                to: query.to,
                bucket_ms,
                devices: Vec::new(),
                next_after_device: None,
            })
        })
    }

    fn place_points(
        &self,
        query: PlacePointsQuery,
    ) -> Pin<Box<dyn Future<Output = Result<PlacePointsResult, LocationServiceError>> + Send + '_>>
    {
        Box::pin(async move {
            let (delay, stall, entered) = {
                let mut st = self.0.lock().unwrap();
                if let Some((s, e)) = st.stalls.pop_front() {
                    (st.op_delay, Some(s), Some(e))
                } else {
                    (st.op_delay, st.stall.take(), st.entered_stall.take())
                }
            };
            if let Some(d) = delay {
                tokio::time::sleep(d).await;
            }
            if let Some(n) = stall {
                let waiter = n.notified();
                if let Some(e) = entered {
                    e.notify_one();
                }
                waiter.await;
            }
            let mut st = self.0.lock().unwrap();
            if st.fail_all {
                return Err(LocationServiceError::Unavailable);
            }
            let is_reader = matches!(
                query.caller,
                penatia_app_http::PlacementCaller::Reader { .. }
            );
            st.last_points_query = Some(query.clone());
            if is_reader && let Some(res) = &st.reader_canned_points {
                return res.clone();
            }
            if let Some(all) = &st.paged_point_devices {
                let after = query.after_device.map_or(0, |d| d.0);
                let mut matched: Vec<PointMomentDevice> = all
                    .iter()
                    .filter(|d| d.device.0 > after)
                    .take(65)
                    .cloned()
                    .collect();
                let next_after_device = if matched.len() > 64 {
                    matched.truncate(64);
                    matched.last().map(|d| d.device)
                } else {
                    None
                };
                let moments = query
                    .at
                    .iter()
                    .map(|&at| PointMoment {
                        at,
                        devices: matched.clone(),
                    })
                    .collect();
                return Ok(PlacePointsResult {
                    place: query.place.canonical_string(),
                    max_age_ms: query.max_age_ms,
                    moments,
                    next_after_device,
                });
            }
            if let Some(res) = &st.canned_points {
                return res.clone();
            }
            Ok(PlacePointsResult {
                place: query.place.canonical_string(),
                max_age_ms: query.max_age_ms,
                moments: Vec::new(),
                next_after_device: None,
            })
        })
    }

    fn device_measurements(
        &self,
        _device: DeviceId,
        _series: Vec<SeriesId>,
        _from: UnixMillis,
        _to: UnixMillis,
    ) -> Pin<
        Box<dyn Future<Output = Result<Vec<MeasurementStats>, LocationServiceError>> + Send + '_>,
    > {
        Box::pin(async move {
            let (delay, stall, entered) = {
                let st = self.0.lock().unwrap();
                (st.op_delay, st.stall.clone(), st.entered_stall.clone())
            };
            if let Some(d) = delay {
                tokio::time::sleep(d).await;
            }
            if let Some(n) = stall {
                let waiter = n.notified();
                if let Some(e) = entered {
                    e.notify_one();
                }
                waiter.await;
            }
            let st = self.0.lock().unwrap();
            if st.fail_all {
                return Err(LocationServiceError::Unavailable);
            }
            if let Some(res) = &st.canned_measurements {
                return res.clone();
            }
            Ok(Vec::new())
        })
    }

    fn audit(
        &self,
        limit: u32,
    ) -> Pin<
        Box<dyn Future<Output = Result<Vec<LocationAuditEvent>, LocationServiceError>> + Send + '_>,
    > {
        Box::pin(async move {
            let (delay, stall, entered) = {
                let st = self.0.lock().unwrap();
                (st.op_delay, st.stall.clone(), st.entered_stall.clone())
            };
            if let Some(d) = delay {
                tokio::time::sleep(d).await;
            }
            if let Some(n) = stall {
                let waiter = n.notified();
                if let Some(e) = entered {
                    e.notify_one();
                }
                waiter.await;
            }
            let st = self.0.lock().unwrap();
            if st.fail_all {
                return Err(LocationServiceError::Unavailable);
            }
            let mut out: Vec<LocationAuditEvent> = st
                .events
                .iter()
                .rev()
                .take(limit as usize)
                .cloned()
                .collect();
            out.shrink_to_fit();
            Ok(out)
        })
    }

    fn audit_filtered(
        &self,
        query: LocationAuditQuery,
    ) -> Pin<Box<dyn Future<Output = Result<LocationAuditPage, LocationServiceError>> + Send + '_>>
    {
        Box::pin(async move {
            let (delay, stall, entered) = {
                let st = self.0.lock().unwrap();
                (st.op_delay, st.stall.clone(), st.entered_stall.clone())
            };
            if let Some(d) = delay {
                tokio::time::sleep(d).await;
            }
            if let Some(n) = stall {
                let waiter = n.notified();
                if let Some(e) = entered {
                    e.notify_one();
                }
                waiter.await;
            }
            let mut st = self.0.lock().unwrap();
            if st.fail_all {
                return Err(LocationServiceError::Unavailable);
            }
            st.last_audit_query = Some(query);
            let mut matched: Vec<LocationAuditEvent> = st
                .events
                .iter()
                .rev()
                .filter(|e| {
                    if let Some(b) = query.before
                        && e.seq >= b
                    {
                        return false;
                    }
                    if let Some(a) = query.after
                        && e.seq <= a
                    {
                        return false;
                    }
                    let Some(pf) = query.place else {
                        return true;
                    };
                    if e.outcome != "changed" {
                        return false;
                    }
                    let snap_site = |s: &Option<LocationAuditSnapshot>| {
                        s.as_ref().and_then(|x| x.site.as_ref()).map(|r| r.id)
                    };
                    let snap_room = |s: &Option<LocationAuditSnapshot>| {
                        s.as_ref().and_then(|x| x.room.as_ref()).map(|r| r.id)
                    };
                    match pf {
                        PlaceFilter::Site(sid) => {
                            e.target
                                .as_ref()
                                .is_some_and(|t| t.kind == "site" && t.id == sid.0)
                                || snap_site(&e.before) == Some(sid.0)
                                || snap_site(&e.after) == Some(sid.0)
                        }
                        PlaceFilter::Room(sid, rid) => {
                            (e.target
                                .as_ref()
                                .is_some_and(|t| t.kind == "room" && t.id == rid.0)
                                && (snap_site(&e.before) == Some(sid.0)
                                    || snap_site(&e.after) == Some(sid.0)))
                                || (snap_site(&e.before) == Some(sid.0)
                                    && snap_room(&e.before) == Some(rid.0))
                                || (snap_site(&e.after) == Some(sid.0)
                                    && snap_room(&e.after) == Some(rid.0))
                        }
                        PlaceFilter::Direct(sid) => {
                            e.op == "place"
                                && ((snap_site(&e.before) == Some(sid.0)
                                    && snap_room(&e.before).is_none())
                                    || (snap_site(&e.after) == Some(sid.0)
                                        && snap_room(&e.after).is_none()))
                        }
                        PlaceFilter::Unassigned => {
                            e.op == "place"
                                && (snap_site(&e.before).is_none() || snap_site(&e.after).is_none())
                        }
                    }
                })
                .cloned()
                .collect();
            let has_more = matched.len() > query.limit as usize;
            matched.truncate(query.limit as usize);
            let next_before = if has_more {
                matched.last().map(|e| e.seq)
            } else {
                None
            };
            Ok(LocationAuditPage {
                events: matched,
                next_before,
            })
        })
    }

    fn log_denial(
        &self,
        principal: Principal,
        op: LocationDenialOp,
    ) -> Pin<Box<dyn Future<Output = Result<(), LocationServiceError>> + Send + '_>> {
        Box::pin(async move {
            let delay = self.0.lock().unwrap().denial_delay;
            if let Some(d) = delay {
                tokio::time::sleep(d).await;
            }
            let mut st = self.0.lock().unwrap();
            if st.fail_denial || st.fail_all {
                return Err(LocationServiceError::Unavailable);
            }
            let seq = st.next_seq;
            st.next_seq += 1;
            let op_str = match op {
                LocationDenialOp::ChangeLocations => "change_locations",
                LocationDenialOp::ReadAudit => "read_audit",
            };
            st.events.push(LocationAuditEvent {
                seq,
                at: 1_800_000_000_000 + seq,
                principal: principal_text(&principal),
                outcome: "denied".into(),
                op: op_str.into(),
                revision: None,
                target: None,
                before: None,
                after: None,
                reason: Some("forbidden".into()),
            });
            Ok(())
        })
    }
}

fn fixture_app(locations: Option<Arc<dyn LocationsService>>) -> App {
    let mut core = Core::in_memory();
    for (key, name) in [("ac1", "Living AC"), ("ac2", "Office AC")] {
        let dev = core
            .declare(DeviceSpec {
                plugin: "test".into(),
                key: key.into(),
                name: name.into(),
                vendor: None,
                model: None,
                endpoints: vec![EndpointSpec {
                    number: 1,
                    device_type: None,
                    label: "ac".into(),
                    capabilities: vec![
                        schema(SETPOINT, Access::READ_WRITE, Fidelity::Assumed),
                        schema(TEMPERATURE, Access::READ, Fidelity::Reported),
                    ],
                }],
            })
            .unwrap();
        core.adopt(dev).unwrap();
        core.ingest("test", key, 1, &SETPOINT, Value::Float(24.0), 1)
            .unwrap();
        core.ingest("test", key, 1, &TEMPERATURE, Value::Float(25.5), 1)
            .unwrap();
    }

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;

    // Principals covering the entire P6 access matrix.
    core.grants_mut()
        .grant(Principal::User(1), Scope::All, Privilege::Admin, None);
    core.grants_mut()
        .grant(Principal::User(2), Scope::All, Privilege::View, None);
    core.grants_mut()
        .grant(Principal::User(3), Scope::All, Privilege::Operate, None);
    core.grants_mut()
        .grant(Principal::User(4), Scope::All, Privilege::Manage, None);
    core.grants_mut().grant(
        Principal::User(5),
        Scope::Device(DeviceId(1)),
        Privilege::Admin,
        None,
    );
    core.grants_mut().grant(
        Principal::User(6),
        Scope::All,
        Privilege::Admin,
        Some(now_ms - 1), // expired
    );
    let revoked_grant =
        core.grants_mut()
            .grant(Principal::User(7), Scope::All, Privilege::Admin, None);
    core.grants_mut().revoke(revoked_grant);
    core.grants_mut()
        .grant(Principal::Agent(1), Scope::All, Privilege::Admin, None);
    core.grants_mut().grant(
        Principal::Integration("plug".into()),
        Scope::All,
        Privilege::Admin,
        None,
    );

    let mut tokens = Tokens::new();
    tokens.insert("admin-user", Principal::User(1));
    tokens.insert("view-user", Principal::User(2));
    tokens.insert("operate-user", Principal::User(3));
    tokens.insert("manage-user", Principal::User(4));
    tokens.insert("scoped-user", Principal::User(5));
    tokens.insert("expired-user", Principal::User(6));
    tokens.insert("revoked-user", Principal::User(7));
    tokens.insert("admin-agent", Principal::Agent(1));
    tokens.insert("admin-integration", Principal::Integration("plug".into()));

    let core = Arc::new(Mutex::new(core));
    let plugin = core.clone();
    let dispatch: Dispatch = Arc::new(move |ticket| {
        let mut core = plugin.lock().unwrap();
        core.ingest(
            "test",
            &ticket.device_key,
            1,
            &SETPOINT,
            ticket.value.clone(),
            2,
        )
        .unwrap();
        core.complete(ticket.command, None, 2).unwrap();
    });
    let history: History = Arc::new(|query: HistoryQuery| {
        Box::pin(async move {
            Ok(query
                .series
                .iter()
                .map(|s| {
                    (
                        *s,
                        vec![HistoryBucket {
                            index: 0,
                            samples: 2,
                            avg: 25.0,
                            min: 24.5,
                            max: 25.5,
                        }],
                    )
                })
                .collect())
        })
    });

    App {
        core,
        tokens: Arc::new(tokens),
        provision: None,
        catalog: Arc::default(),
        dispatch: Some(dispatch),
        history: Some(history),
        locations,
        updates: None,
        web: None,
    }
}

async fn raw_call(
    app: &App,
    method: &str,
    path: &str,
    token: Option<&str>,
    content_type: Option<&str>,
    body: Option<&str>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut req = Request::builder().method(method).uri(path);
    if let Some(t) = token {
        req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    if let Some(ct) = content_type {
        req = req.header(header::CONTENT_TYPE, ct);
    }
    let body = body.map_or_else(Body::empty, |s| Body::from(s.to_owned()));
    let resp = router(app.clone())
        .oneshot(req.body(body).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, headers, bytes)
}

async fn json_call(
    app: &App,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<Json_>,
) -> (StatusCode, HeaderMap, Json_) {
    let body_str = body.map(|b| b.to_string());
    let ct = body_str.as_ref().map(|_| "application/json");
    let (status, headers, bytes) =
        raw_call(app, method, path, token, ct, body_str.as_deref()).await;
    let parsed: Json_ = serde_json::from_slice(&bytes).unwrap_or(Json_::Null);
    (status, headers, parsed)
}

#[tokio::test]
async fn locations_http_matrix() {
    let svc = MemoryLocations::new(&[DeviceId(1), DeviceId(2)]);
    let app = fixture_app(Some(Arc::new(svc.clone())));

    // Seed two sites, two rooms; place device 1 in Site 1 / Room 1, leave Site 2 and Room 2 empty!
    let (st, _, b) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"create_site","revision":0,"name":"Home"})),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let s1 = b["id"].as_i64().unwrap();
    let (_, _, b) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"create_site","revision":1,"name":"Empty Site"})),
    )
    .await;
    let s2 = b["id"].as_i64().unwrap();
    let (_, _, b) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"create_room","revision":2,"site_id":s1,"name":"Study"})),
    )
    .await;
    let r1 = b["id"].as_i64().unwrap();
    let (_, _, _) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"create_room","revision":3,"site_id":s1,"name":"Empty Room"})),
    )
    .await;
    let (_, _, _) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"place","revision":4,"device_id":1,"site_id":s1,"room_id":r1})),
    )
    .await;

    // Seed a durable-only device (DeviceId(99), absent from Core::visible_devices) placed in
    // its own unique site/room path ("Hidden Site" / "Hidden Vault") to prove post-I/O visibility
    // intersection and reader parent closure exclude invisible devices and their unique paths.
    {
        let mut st = svc.0.lock().unwrap();
        let hidden_site = SiteId(st.next_site_id);
        st.next_site_id += 1;
        let hidden_room = RoomId(st.next_room_id);
        st.next_room_id += 1;
        st.catalog.sites.insert(
            hidden_site,
            Site {
                id: hidden_site,
                name: LocationName::parse("Hidden Site").unwrap(),
            },
        );
        st.catalog.rooms.insert(
            hidden_room,
            Room {
                id: hidden_room,
                site_id: hidden_site,
                name: LocationName::parse("Hidden Vault").unwrap(),
            },
        );
        st.catalog
            .placements
            .insert(DeviceId(99), Placement::Room(hidden_site, hidden_room));
    }

    // Admin snapshot sees all sites (including empty and hidden-device site), all rooms, revision,
    // can_manage:true, and ONLY exact visible device placements [1, 2] (durable-only 99 excluded).
    let (st, hdrs, snap) =
        json_call(&app, "GET", "/api/v1/locations", Some("admin-user"), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(hdrs[header::CACHE_CONTROL], "no-store");
    assert_eq!(snap["can_manage"], true);
    assert_eq!(snap["revision"], 5);
    assert_eq!(snap["sites"].as_array().unwrap().len(), 3);
    assert_eq!(snap["rooms"].as_array().unwrap().len(), 3);
    let admin_ids: Vec<i64> = snap["placements"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["device_id"].as_i64().unwrap())
        .collect();
    assert_eq!(
        admin_ids,
        vec![1, 2],
        "durable-only device 99 must be hidden"
    );

    let catalog_before_matrix = svc.0.lock().unwrap().catalog.clone();
    let rev_before_matrix = svc.0.lock().unwrap().revision;

    let assert_sanitized_denial = |events: &[LocationAuditEvent], expected_op: &str| {
        let last = events.last().expect("denial event must be appended");
        assert_eq!(last.outcome, "denied");
        assert_eq!(last.op, expected_op);
        assert_eq!(last.reason.as_deref(), Some("forbidden"));
        assert!(
            last.revision.is_none()
                && last.target.is_none()
                && last.before.is_none()
                && last.after.is_none()
        );
    };

    // Permitted readers (View / Operate / Manage on All):
    // - Snapshot succeeds with can_manage:false, NO revision key, exact visible IDs [1, 2],
    //   ONLY referenced parent closure (s1, r1), NO empty site/room, NO Hidden Site/Hidden Vault!
    // - POST (all 7 ops) -> 403 + 1 sanitized denial event per call, zero mutations!
    // - Audit GET -> 403 + 1 sanitized denial event, zero mutations!
    let all_ops = [
        json!({"op":"create_site","revision":5,"name":"X"}),
        json!({"op":"rename_site","revision":5,"site_id":s1,"name":"X"}),
        json!({"op":"delete_site","revision":5,"site_id":s2}),
        json!({"op":"create_room","revision":5,"site_id":s1,"name":"X"}),
        json!({"op":"rename_room","revision":5,"room_id":r1,"name":"X"}),
        json!({"op":"delete_room","revision":5,"room_id":r1}),
        json!({"op":"place","revision":5,"device_id":1,"site_id":null,"room_id":null}),
    ];

    for reader in ["view-user", "operate-user", "manage-user"] {
        let before_events = svc.events().len();
        let (st, hdrs, body) =
            json_call(&app, "GET", "/api/v1/locations", Some(reader), None).await;
        assert_eq!(st, StatusCode::OK, "{reader}");
        assert_eq!(hdrs[header::CACHE_CONTROL], "no-store");
        assert_eq!(body["can_manage"], false);
        assert!(
            body.get("revision").is_none(),
            "reader must not see revision"
        );
        assert_eq!(body["sites"], json!([{"id": s1, "name": "Home"}]));
        assert_eq!(
            body["rooms"],
            json!([{"id": r1, "site_id": s1, "name": "Study"}])
        );
        let reader_ids: Vec<i64> = body["placements"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["device_id"].as_i64().unwrap())
            .collect();
        assert_eq!(reader_ids, vec![1, 2], "{reader} visible IDs");
        let body_text = body.to_string();
        assert!(
            !body_text.contains("Hidden Site") && !body_text.contains("Hidden Vault"),
            "{reader} must not see hidden device path: {body_text}"
        );
        assert_eq!(svc.events().len(), before_events);

        for op in &all_ops {
            let n = svc.events().len();
            let (st, hdrs, err) = json_call(
                &app,
                "POST",
                "/api/v1/locations",
                Some(reader),
                Some(op.clone()),
            )
            .await;
            assert_eq!(st, StatusCode::FORBIDDEN, "{reader} {op}");
            assert_eq!(hdrs[header::CACHE_CONTROL], "no-store");
            assert_eq!(err["code"], "forbidden");
            let events = svc.events();
            assert_eq!(events.len(), n + 1);
            assert_sanitized_denial(&events, "change_locations");
            assert_eq!(svc.0.lock().unwrap().revision, rev_before_matrix);
            assert_eq!(svc.0.lock().unwrap().catalog, catalog_before_matrix);
        }

        let n = svc.events().len();
        let (st, hdrs, err) =
            json_call(&app, "GET", "/api/v1/locations/audit", Some(reader), None).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{reader} audit");
        assert_eq!(hdrs[header::CACHE_CONTROL], "no-store");
        assert_eq!(err["code"], "forbidden");
        let events = svc.events();
        assert_eq!(events.len(), n + 1);
        assert_sanitized_denial(&events, "read_audit");
        assert_eq!(svc.0.lock().unwrap().revision, rev_before_matrix);
        assert_eq!(svc.0.lock().unwrap().catalog, catalog_before_matrix);
    }

    // Forbidden callers: scoped-only user, expired user, revoked user, global Admin agent,
    // global Admin integration.
    // - GET /api/v1/locations -> 403 and ZERO denial events logged!
    // - POST /api/v1/locations (malformed non-JSON AND all 7 ops) -> 403 + 1 sanitized denial each!
    // - GET /api/v1/locations/audit -> 403 + 1 sanitized denial!
    // - Domain state and revision remain completely unchanged after every call!
    for caller in [
        "scoped-user",
        "expired-user",
        "revoked-user",
        "admin-agent",
        "admin-integration",
    ] {
        let before = svc.events().len();
        let (st, hdrs, err) = json_call(&app, "GET", "/api/v1/locations", Some(caller), None).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{caller} GET");
        assert_eq!(hdrs[header::CACHE_CONTROL], "no-store");
        assert_eq!(err["code"], "forbidden");
        assert_eq!(
            svc.events().len(),
            before,
            "GET /api/v1/locations 403 must NOT log a denial ({caller})"
        );

        // Send deliberately invalid non-JSON body to verify authorization precedes body parsing.
        let n = svc.events().len();
        let (st, hdrs, bytes) = raw_call(
            &app,
            "POST",
            "/api/v1/locations",
            Some(caller),
            Some("text/plain"),
            Some("not-json"),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{caller} malformed POST");
        assert_eq!(hdrs[header::CACHE_CONTROL], "no-store");
        assert_eq!(
            serde_json::from_slice::<Json_>(&bytes).unwrap()["code"],
            "forbidden"
        );
        let events = svc.events();
        assert_eq!(events.len(), n + 1);
        assert_sanitized_denial(&events, "change_locations");
        assert_eq!(svc.0.lock().unwrap().revision, rev_before_matrix);
        assert_eq!(svc.0.lock().unwrap().catalog, catalog_before_matrix);

        // Reuse all 7 structured ops for every forbidden caller class.
        for op in &all_ops {
            let n = svc.events().len();
            let (st, hdrs, err) = json_call(
                &app,
                "POST",
                "/api/v1/locations",
                Some(caller),
                Some(op.clone()),
            )
            .await;
            assert_eq!(st, StatusCode::FORBIDDEN, "{caller} {op}");
            assert_eq!(hdrs[header::CACHE_CONTROL], "no-store");
            assert_eq!(err["code"], "forbidden");
            let events = svc.events();
            assert_eq!(events.len(), n + 1);
            assert_sanitized_denial(&events, "change_locations");
            assert_eq!(svc.0.lock().unwrap().revision, rev_before_matrix);
            assert_eq!(svc.0.lock().unwrap().catalog, catalog_before_matrix);
        }

        let n = svc.events().len();
        let (st, hdrs, err) =
            json_call(&app, "GET", "/api/v1/locations/audit", Some(caller), None).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{caller} audit");
        assert_eq!(hdrs[header::CACHE_CONTROL], "no-store");
        assert_eq!(err["code"], "forbidden");
        let events = svc.events();
        assert_eq!(events.len(), n + 1);
        assert_sanitized_denial(&events, "read_audit");
        assert_eq!(svc.0.lock().unwrap().revision, rev_before_matrix);
        assert_eq!(svc.0.lock().unwrap().catalog, catalog_before_matrix);
    }

    // Unauthenticated / unknown bearer -> 401 and ZERO denial events!
    let before = svc.events().len();
    for tok in [None, Some("bogus-token")] {
        for (m, p) in [
            ("GET", "/api/v1/locations"),
            ("POST", "/api/v1/locations"),
            ("GET", "/api/v1/locations/audit"),
        ] {
            let (st, hdrs, err) = json_call(&app, m, p, tok, None).await;
            assert_eq!(st, StatusCode::UNAUTHORIZED);
            assert_eq!(hdrs[header::CACHE_CONTROL], "no-store");
            assert_eq!(err["code"], "unauthorized");
        }
    }
    assert_eq!(svc.events().len(), before);

    // Denial logging failure still returns 403 unchanged!
    svc.0.lock().unwrap().fail_denial = true;
    let (st, _, err) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("view-user"),
        Some(json!({"op":"create_site","revision":5,"name":"X"})),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(err["code"], "forbidden");
    svc.0.lock().unwrap().fail_denial = false;

    // Placement preserves command and telemetry rights for operate-user / view-user.
    let (st, _, cmd) = json_call(
        &app,
        "POST",
        "/api/v1/commands",
        Some("operate-user"),
        Some(json!({"device":1,"endpoint":1,"capability":"0x0201/0x0011","value":22.5})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{cmd}");
    let (st, _, _) = json_call(
        &app,
        "GET",
        "/api/v1/devices/1/telemetry?from=0&to=10000&buckets=2",
        Some("view-user"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn locations_http_status_contract() {
    let svc = MemoryLocations::new(&[DeviceId(1), DeviceId(2)]);
    let app = fixture_app(Some(Arc::new(svc.clone())));

    // 404 disabled when service is None (for authorized callers; 401/403 still win first).
    let disabled_app = fixture_app(None);
    for (m, p, tok) in [
        ("GET", "/api/v1/locations", "admin-user"),
        ("GET", "/api/v1/locations", "view-user"),
        ("POST", "/api/v1/locations", "admin-user"),
        ("GET", "/api/v1/locations/audit", "admin-user"),
    ] {
        let (st, hdrs, err) = json_call(&disabled_app, m, p, Some(tok), None).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{m} {p} {tok}");
        assert_eq!(hdrs[header::CACHE_CONTROL], "no-store");
        assert_eq!(err["code"], "disabled");
    }

    // 400 bad_request cases.
    let bad_bodies: &[(&str, Option<&str>, &str)] = &[
        (
            "missing content-type",
            None,
            r#"{"op":"create_site","revision":0,"name":"A"}"#,
        ),
        (
            "wrong content-type",
            Some("text/plain"),
            r#"{"op":"create_site","revision":0,"name":"A"}"#,
        ),
        ("malformed json", Some("application/json"), r#"{"op":"#),
        ("non-object json", Some("application/json"), r#"[]"#),
        (
            "missing op",
            Some("application/json"),
            r#"{"revision":0,"name":"A"}"#,
        ),
        (
            "missing revision",
            Some("application/json"),
            r#"{"op":"create_site","name":"A"}"#,
        ),
        (
            "unknown op",
            Some("application/json"),
            r#"{"op":"reparent","revision":0}"#,
        ),
        (
            "extra key",
            Some("application/json"),
            r#"{"op":"create_site","revision":0,"name":"A","extra":1}"#,
        ),
        (
            "duplicate key",
            Some("application/json"),
            r#"{"op":"create_site","revision":0,"name":"A","name":"B"}"#,
        ),
        (
            "duplicate revision",
            Some("application/json"),
            r#"{"op":"create_site","revision":0,"revision":1,"name":"A"}"#,
        ),
        (
            "negative revision",
            Some("application/json"),
            r#"{"op":"create_site","revision":-1,"name":"A"}"#,
        ),
        (
            "float revision",
            Some("application/json"),
            r#"{"op":"create_site","revision":0.0,"name":"A"}"#,
        ),
        (
            "unsafe revision",
            Some("application/json"),
            r#"{"op":"create_site","revision":9007199254740992,"name":"A"}"#,
        ),
        (
            "zero id",
            Some("application/json"),
            r#"{"op":"delete_site","revision":0,"site_id":0}"#,
        ),
        (
            "null id where forbidden",
            Some("application/json"),
            r#"{"op":"delete_site","revision":0,"site_id":null}"#,
        ),
        (
            "non-string name",
            Some("application/json"),
            r#"{"op":"create_site","revision":0,"name":123}"#,
        ),
        (
            "place missing room_id",
            Some("application/json"),
            r#"{"op":"place","revision":0,"device_id":1,"site_id":null}"#,
        ),
        (
            "place missing site_id",
            Some("application/json"),
            r#"{"op":"place","revision":0,"device_id":1,"room_id":null}"#,
        ),
    ];
    for (label, ct, body) in bad_bodies {
        let (st, hdrs, bytes) = raw_call(
            &app,
            "POST",
            "/api/v1/locations",
            Some("admin-user"),
            *ct,
            Some(body),
        )
        .await;
        let err: Json_ = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(st, StatusCode::BAD_REQUEST, "{label}: {err}");
        assert_eq!(hdrs[header::CACHE_CONTROL], "no-store");
        assert_eq!(err["code"], "bad_request", "{label}");
    }
    // Invalid query params on all three routes -> 400 bad_request.
    for (m, p) in [
        ("GET", "/api/v1/locations?foo=1"),
        ("POST", "/api/v1/locations?foo=1"),
        ("GET", "/api/v1/locations/audit?"),
        ("GET", "/api/v1/locations/audit?limit=0"),
        ("GET", "/api/v1/locations/audit?limit=101"),
        ("GET", "/api/v1/locations/audit?limit=+10"),
        ("GET", "/api/v1/locations/audit?limit=abc"),
        ("GET", "/api/v1/locations/audit?limit=10&limit=20"),
        ("GET", "/api/v1/locations/audit?foo=1"),
    ] {
        let (st, hdrs, err) = json_call(&app, m, p, Some("admin-user"), None).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{m} {p}");
        assert_eq!(hdrs[header::CACHE_CONTROL], "no-store");
        assert_eq!(err["code"], "bad_request");
    }

    // Create + rename + no-op + place + conflict + 422 + 404.
    let (st, _, b) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"create_site","revision":0,"name":"Home"})),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(b, json!({"revision":1,"changed":true,"id":1}));

    // 409 stale_revision
    let (st, _, err) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"rename_site","revision":0,"site_id":1,"name":"Home"})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(err["code"], "stale_revision");
    assert!(err.get("device_count").is_none() && err.get("room_count").is_none());

    // 200 no-op
    let (st, _, b) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"rename_site","revision":1,"site_id":1,"name":"  Home  "})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(b, json!({"revision":1,"changed":false,"id":1}));

    // 409 duplicate_name
    let (st, _, err) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"create_site","revision":1,"name":"HOME"})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(err["code"], "duplicate_name");

    // 422 invalid_name
    let (st, _, err) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"create_site","revision":1,"name":"Bad\u{200B}Name"})),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(err["code"], "invalid_name");

    // Create site 2 and room 1 in site 1.
    let (st, _, _) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"create_site","revision":1,"name":"Office"})),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let (st, _, _) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"create_room","revision":2,"site_id":1,"name":"Study"})),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);

    // 422 room_not_in_site: null site + room, and conflicting existing parents (site 2 + room 1).
    for payload in [
        json!({"op":"place","revision":3,"device_id":1,"site_id":null,"room_id":1}),
        json!({"op":"place","revision":3,"device_id":1,"site_id":2,"room_id":1}),
    ] {
        let (st, _, err) = json_call(
            &app,
            "POST",
            "/api/v1/locations",
            Some("admin-user"),
            Some(payload),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(err["code"], "room_not_in_site");
    }

    // 404 not_found: missing site, missing room, invisible/unknown device, and Decision-1
    // mixed-invalid cases (existence checked before name parse on rename/create_room,
    // missing site checked before room-parent mismatch on place).
    for payload in [
        json!({"op":"delete_site","revision":3,"site_id":99}),
        json!({"op":"delete_room","revision":3,"room_id":99}),
        json!({"op":"place","revision":3,"device_id":99,"site_id":null,"room_id":null}),
        json!({"op":"place","revision":3,"device_id":1,"site_id":1,"room_id":99}),
        json!({"op":"rename_site","revision":3,"site_id":99,"name":"Bad\u{200B}Name"}),
        json!({"op":"create_room","revision":3,"site_id":99,"name":"Bad\u{200B}Name"}),
        json!({"op":"rename_room","revision":3,"room_id":99,"name":"Bad\u{200B}Name"}),
        json!({"op":"place","revision":3,"device_id":1,"site_id":99,"room_id":1}),
    ] {
        let (st, _, err) = json_call(
            &app,
            "POST",
            "/api/v1/locations",
            Some("admin-user"),
            Some(payload.clone()),
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{payload}");
        assert_eq!(err["code"], "not_found", "{payload}");
    }

    // Place device 1 in site 1 / room 1, then test 409 not_empty (exact device_count & room_count).
    let (st, _, b) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"place","revision":3,"device_id":1,"site_id":1,"room_id":1})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(b, json!({"revision":4,"changed":true,"id":1}));

    let (st, _, err) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"delete_site","revision":4,"site_id":1})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(err["code"], "not_empty");
    assert_eq!(err["device_count"], 1);
    assert_eq!(err["room_count"], 1);

    let (st, _, err) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"delete_room","revision":4,"room_id":1})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(err["code"], "not_empty");
    assert_eq!(err["device_count"], 1);
    assert_eq!(err["room_count"], 0);

    // 409 registration_pending for a device visible in Core but absent from durable storage.
    svc.0.lock().unwrap().pending_devices.push(DeviceId(2));
    let (st, _, err) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"place","revision":4,"device_id":2,"site_id":1,"room_id":null})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(err["code"], "registration_pending");
    svc.0.lock().unwrap().pending_devices.clear();

    // 409 limit (fill to 32 sites).
    let mut rev = 4;
    for i in 3..=32 {
        let (st, _, b) = json_call(
            &app,
            "POST",
            "/api/v1/locations",
            Some("admin-user"),
            Some(json!({"op":"create_site","revision":rev,"name":format!("S{i}")})),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        rev = b["revision"].as_i64().unwrap();
    }
    let (st, _, err) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"create_site","revision":rev,"name":"S33"})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(err["code"], "limit");

    // Decision-1 pin: create_site parses the name before checking the 32-site limit (422).
    let (st, _, err) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"create_site","revision":rev,"name":"Bad\u{200B}Name"})),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(err["code"], "invalid_name");

    // Oversized bodies (just over 16 KiB and over Axum's 2 MiB default) stay inside the
    // location JSON + no-store error contract with 401 -> 403 (+ 1 sanitized denial) -> 404 -> 400.
    let disabled_app = fixture_app(None);
    for (label, pad_len) in [
        ("over-16kib", 16 * 1024 + 64),
        ("over-2mib", 2 * 1024 * 1024 + 1024),
    ] {
        let payload = format!(
            r#"{{"op":"create_site","revision":{rev},"name":"{}"}}"#,
            "a".repeat(pad_len)
        );
        assert!(payload.len() > pad_len);
        let rev_before = svc.0.lock().unwrap().revision;
        let sites_before = svc.0.lock().unwrap().catalog.sites.len();

        // 1. Unknown bearer -> 401 unauthorized, JSON + no-store, 0 denials, 0 mutations.
        let events_before = svc.events().len();
        let (st, hdrs, bytes) = raw_call(
            &app,
            "POST",
            "/api/v1/locations",
            Some("unknown-token"),
            Some("application/json"),
            Some(&payload),
        )
        .await;
        let err: Json_ = serde_json::from_slice(&bytes).expect("401 body must be JSON");
        assert_eq!(st, StatusCode::UNAUTHORIZED, "{label} 401");
        assert_eq!(
            hdrs[header::CONTENT_TYPE],
            "application/json",
            "{label} 401"
        );
        assert_eq!(hdrs[header::CACHE_CONTROL], "no-store", "{label} 401");
        assert_eq!(err["code"], "unauthorized", "{label} 401");
        assert_eq!(svc.events().len(), events_before);

        // 2. Forbidden caller with service enabled -> 403 + 1 sanitized denial, JSON + no-store.
        for forbidden in ["view-user", "admin-agent"] {
            let events_before = svc.events().len();
            let (st, hdrs, bytes) = raw_call(
                &app,
                "POST",
                "/api/v1/locations",
                Some(forbidden),
                Some("application/json"),
                Some(&payload),
            )
            .await;
            let err: Json_ = serde_json::from_slice(&bytes).expect("403 body must be JSON");
            assert_eq!(st, StatusCode::FORBIDDEN, "{label} {forbidden}");
            assert_eq!(
                hdrs[header::CONTENT_TYPE],
                "application/json",
                "{label} {forbidden}"
            );
            assert_eq!(
                hdrs[header::CACHE_CONTROL],
                "no-store",
                "{label} {forbidden}"
            );
            assert_eq!(err["code"], "forbidden", "{label} {forbidden}");
            let events = svc.events();
            assert_eq!(events.len(), events_before + 1, "{label} {forbidden}");
            let last = events.last().unwrap();
            assert_eq!(last.outcome, "denied");
            assert_eq!(last.op, "change_locations");
            assert_eq!(last.reason.as_deref(), Some("forbidden"));
            assert!(
                last.revision.is_none()
                    && last.target.is_none()
                    && last.before.is_none()
                    && last.after.is_none()
            );
        }

        // 3. Authorized admin without configured service -> 404 disabled, JSON + no-store.
        let (st, hdrs, bytes) = raw_call(
            &disabled_app,
            "POST",
            "/api/v1/locations",
            Some("admin-user"),
            Some("application/json"),
            Some(&payload),
        )
        .await;
        let err: Json_ = serde_json::from_slice(&bytes).expect("404 body must be JSON");
        assert_eq!(st, StatusCode::NOT_FOUND, "{label} disabled");
        assert_eq!(
            hdrs[header::CONTENT_TYPE],
            "application/json",
            "{label} disabled"
        );
        assert_eq!(hdrs[header::CACHE_CONTROL], "no-store", "{label} disabled");
        assert_eq!(err["code"], "disabled", "{label} disabled");

        // 4. Enabled admin -> 400 bad_request, JSON + no-store, 0 denials, 0 mutations.
        let events_before = svc.events().len();
        let (st, hdrs, bytes) = raw_call(
            &app,
            "POST",
            "/api/v1/locations",
            Some("admin-user"),
            Some("application/json"),
            Some(&payload),
        )
        .await;
        let err: Json_ = serde_json::from_slice(&bytes).expect("400 body must be JSON");
        assert_eq!(st, StatusCode::BAD_REQUEST, "{label} admin");
        assert_eq!(
            hdrs[header::CONTENT_TYPE],
            "application/json",
            "{label} admin"
        );
        assert_eq!(hdrs[header::CACHE_CONTROL], "no-store", "{label} admin");
        assert_eq!(err["code"], "bad_request", "{label} admin");
        assert_eq!(svc.events().len(), events_before);
        assert_eq!(svc.0.lock().unwrap().revision, rev_before);
        assert_eq!(svc.0.lock().unwrap().catalog.sites.len(), sites_before);
    }

    // Audit endpoint: newest seq first, exact 10 keys on every event, limit respected.
    let (st, hdrs, audit) = json_call(
        &app,
        "GET",
        "/api/v1/locations/audit?limit=3",
        Some("admin-user"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(hdrs[header::CACHE_CONTROL], "no-store");
    let events = audit["events"].as_array().unwrap();
    assert_eq!(events.len(), 3);
    assert!(events[0]["seq"].as_i64().unwrap() > events[1]["seq"].as_i64().unwrap());
    let expected_keys: BTreeMap<&str, ()> = [
        "seq",
        "at",
        "principal",
        "outcome",
        "op",
        "revision",
        "target",
        "before",
        "after",
        "reason",
    ]
    .into_iter()
    .map(|k| (k, ()))
    .collect();
    for ev in events {
        let keys: BTreeMap<&str, ()> = ev
            .as_object()
            .unwrap()
            .keys()
            .map(|k| (k.as_str(), ()))
            .collect();
        assert_eq!(keys, expected_keys);
    }

    // 503 unavailable (sanitized, no SQL details).
    svc.0.lock().unwrap().fail_all = true;
    let (st, hdrs, err) =
        json_call(&app, "GET", "/api/v1/locations", Some("admin-user"), None).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(hdrs[header::CACHE_CONTROL], "no-store");
    assert_eq!(err["code"], "unavailable");
    assert!(
        !err["error"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("sql")
    );
    svc.0.lock().unwrap().fail_all = false;

    // 4 s timeout produces 503 unavailable.
    svc.0.lock().unwrap().op_delay = Some(Duration::from_secs(5));
    let started = Instant::now();
    let (st, _, err) = json_call(&app, "GET", "/api/v1/locations", Some("admin-user"), None).await;
    let elapsed = started.elapsed();
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(err["code"], "unavailable");
    assert!(
        elapsed >= Duration::from_millis(3800) && elapsed < Duration::from_secs(5),
        "expected ~4s timeout, got {elapsed:?}"
    );
}

#[tokio::test]
async fn locations_stall_does_not_block_registry() {
    let svc = MemoryLocations::new(&[DeviceId(1), DeviceId(2)]);
    let notify = Arc::new(Notify::new());
    svc.0.lock().unwrap().stall = Some(notify.clone());
    let app = fixture_app(Some(Arc::new(svc)));

    let app_for_stall = app.clone();
    let stalled = tokio::spawn(async move {
        json_call(
            &app_for_stall,
            "GET",
            "/api/v1/locations",
            Some("admin-user"),
            None,
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Registry read completes immediately while location I/O is stalled (core mutex not held).
    let started = Instant::now();
    let (st, _, body) = json_call(&app, "GET", "/api/v1/devices", Some("admin-user"), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["devices"].as_array().unwrap().len(), 2);
    assert!(
        started.elapsed() < Duration::from_millis(250),
        "registry read blocked on stalled location I/O"
    );

    notify.notify_waiters();
    let (st, _, _) = stalled.await.unwrap();
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn locations_stalled_post_body_grant_recheck() {
    // Stream a POST /api/v1/locations body slowly over real loopback HTTP/1.1, then
    // downgrade or revoke the caller's Admin grant while `to_bytes` is awaiting the
    // remaining bytes:
    //   1. Admin -> Reader (Scope::All, Privilege::View)
    //   2. Admin -> device-scoped Admin (Scope::Device(1), Privilege::Admin)
    //   3. Admin -> revoked (all grants removed)
    // In every case, completing the body MUST return 403 forbidden with JSON +
    // Cache-Control: no-store, leave revision & catalog unchanged (no mutation event),
    // and record exactly one sanitized `change_locations` denial (matching the
    // post-await denial contract on `GET /api/v1/locations/audit`).
    enum Mutation {
        DowngradeReader,
        DowngradeScoped,
        RevokeAll,
    }

    for (label, change) in [
        ("admin->reader", Mutation::DowngradeReader),
        ("admin->scoped", Mutation::DowngradeScoped),
        ("admin->revoked", Mutation::RevokeAll),
    ] {
        let svc = MemoryLocations::new(&[DeviceId(1), DeviceId(2)]);
        let app = fixture_app(Some(Arc::new(svc.clone())));
        let rev_before = svc.0.lock().unwrap().revision;
        let catalog_before = svc.0.lock().unwrap().catalog.clone();
        let events_before = svc.events().len();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = Arc::new(Notify::new());
        let shutdown_rx = shutdown.clone();
        let app_srv = app.clone();
        let srv = tokio::spawn(async move {
            let _ = serve(listener, app_srv, async move {
                shutdown_rx.notified().await;
            })
            .await;
        });

        let part1 = r#"{"op":"create_site","#;
        let part2 = r#""revision":0,"name":"Stalled Site"}"#;
        let total_len = part1.len() + part2.len();
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let head = format!(
            "POST /api/v1/locations HTTP/1.1\r\n\
             Host: {addr}\r\n\
             Authorization: Bearer admin-user\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {total_len}\r\n\
             Connection: close\r\n\
             \r\n\
             {part1}"
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();

        // Confirm the pre-body auth check passed and the server is parked awaiting the rest of the body.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut probe = [0u8; 16];
        assert!(
            matches!(
                stream.try_read(&mut probe),
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock
            ),
            "{label}: expected handler to wait in to_bytes after passing pre-body auth"
        );

        // Downgrade or revoke the caller's Admin grant mid-body.
        {
            let mut core = app.core.lock().unwrap();
            let ids: Vec<_> = core
                .grants()
                .of(&Principal::User(1))
                .map(|g| g.id)
                .collect();
            for id in ids {
                core.grants_mut().revoke(id);
            }
            match change {
                Mutation::DowngradeReader => {
                    core.grants_mut()
                        .grant(Principal::User(1), Scope::All, Privilege::View, None);
                }
                Mutation::DowngradeScoped => {
                    core.grants_mut().grant(
                        Principal::User(1),
                        Scope::Device(DeviceId(1)),
                        Privilege::Admin,
                        None,
                    );
                }
                Mutation::RevokeAll => {}
            }
        }

        // Still parked in to_bytes until the remaining bytes arrive.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            matches!(
                stream.try_read(&mut probe),
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock
            ),
            "{label}: expected handler still waiting for remaining body bytes"
        );

        // Complete the body and read the HTTP/1.1 response.
        stream.write_all(part2.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
        let mut raw_resp = Vec::new();
        stream.read_to_end(&mut raw_resp).await.unwrap();
        let resp_text = String::from_utf8(raw_resp).expect("utf-8 HTTP response");
        let (head_text, body_text) = resp_text
            .split_once("\r\n\r\n")
            .expect("HTTP headers/body separator");
        let first_line = head_text.lines().next().unwrap_or("");
        assert!(
            first_line.starts_with("HTTP/1.1 403 "),
            "{label}: expected 403, got {first_line:?}\n{resp_text}"
        );
        let lower_headers = head_text.to_ascii_lowercase();
        assert!(
            lower_headers.contains("content-type: application/json"),
            "{label}: missing application/json content-type\n{head_text}"
        );
        assert!(
            lower_headers.contains("cache-control: no-store"),
            "{label}: missing Cache-Control: no-store\n{head_text}"
        );
        let err: Json_ = serde_json::from_str(body_text).expect("valid JSON error body");
        assert_eq!(err["code"], "forbidden", "{label}: {err}");

        // Revision and catalog are completely unchanged; zero mutation events; one sanitized denial.
        assert_eq!(svc.0.lock().unwrap().revision, rev_before, "{label}");
        assert_eq!(svc.0.lock().unwrap().catalog, catalog_before, "{label}");
        let events = svc.events();
        assert_eq!(events.len(), events_before + 1, "{label}");
        assert!(
            events.iter().all(|e| e.outcome != "changed"),
            "{label}: no mutation event may be recorded"
        );
        let last = events.last().unwrap();
        assert_eq!(last.outcome, "denied", "{label}");
        assert_eq!(last.op, "change_locations", "{label}");
        assert_eq!(last.reason.as_deref(), Some("forbidden"), "{label}");
        assert!(
            last.revision.is_none()
                && last.target.is_none()
                && last.before.is_none()
                && last.after.is_none(),
            "{label}: denial must be sanitized"
        );

        shutdown.notify_one();
        srv.await.unwrap();
    }
}

#[tokio::test]
async fn locations_stalled_grant_recheck() {
    // 1. Stall GET /api/v1/locations as global Admin; revoke grant before release ->
    //    403 forbidden with ZERO denial logs.
    {
        let svc = MemoryLocations::new(&[DeviceId(1), DeviceId(2)]);
        let app = fixture_app(Some(Arc::new(svc.clone())));
        let _ = json_call(
            &app,
            "POST",
            "/api/v1/locations",
            Some("admin-user"),
            Some(json!({"op":"create_site","revision":0,"name":"Home"})),
        )
        .await;
        let release = Arc::new(Notify::new());
        let entered = Arc::new(Notify::new());
        {
            let mut st = svc.0.lock().unwrap();
            st.stall = Some(release.clone());
            st.entered_stall = Some(entered.clone());
        }
        let events_before = svc.events().len();
        let app_clone = app.clone();
        let stalled = tokio::spawn(async move {
            json_call(
                &app_clone,
                "GET",
                "/api/v1/locations",
                Some("admin-user"),
                None,
            )
            .await
        });
        entered.notified().await;

        // Revoke every grant for User(1) while snapshot I/O is in flight.
        {
            let mut core = app.core.lock().unwrap();
            let ids: Vec<_> = core
                .grants()
                .of(&Principal::User(1))
                .map(|g| g.id)
                .collect();
            for id in ids {
                core.grants_mut().revoke(id);
            }
        }
        release.notify_waiters();
        let (st, hdrs, err) = stalled.await.unwrap();
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert_eq!(hdrs[header::CACHE_CONTROL], "no-store");
        assert_eq!(err["code"], "forbidden");
        assert_eq!(
            svc.events().len(),
            events_before,
            "post-await snapshot 403 must NOT log a denial"
        );
    }

    // 2. Stall GET /api/v1/locations as global Admin; downgrade grant to global View reader
    //    before release -> 200 OK with newly filtered reader response (no revision, no empty site)
    //    and ZERO denial logs.
    {
        let svc = MemoryLocations::new(&[DeviceId(1), DeviceId(2)]);
        let app = fixture_app(Some(Arc::new(svc.clone())));
        let (_, _, s1) = json_call(
            &app,
            "POST",
            "/api/v1/locations",
            Some("admin-user"),
            Some(json!({"op":"create_site","revision":0,"name":"Home"})),
        )
        .await;
        let s1_id = s1["id"].as_i64().unwrap();
        let _ = json_call(
            &app,
            "POST",
            "/api/v1/locations",
            Some("admin-user"),
            Some(json!({"op":"create_site","revision":1,"name":"Admin Empty"})),
        )
        .await;
        let _ = json_call(
            &app,
            "POST",
            "/api/v1/locations",
            Some("admin-user"),
            Some(json!({"op":"place","revision":2,"device_id":1,"site_id":s1_id,"room_id":null})),
        )
        .await;
        let release = Arc::new(Notify::new());
        let entered = Arc::new(Notify::new());
        {
            let mut st = svc.0.lock().unwrap();
            st.stall = Some(release.clone());
            st.entered_stall = Some(entered.clone());
        }
        let events_before = svc.events().len();
        let app_clone = app.clone();
        let stalled = tokio::spawn(async move {
            json_call(
                &app_clone,
                "GET",
                "/api/v1/locations",
                Some("admin-user"),
                None,
            )
            .await
        });
        entered.notified().await;

        {
            let mut core = app.core.lock().unwrap();
            let ids: Vec<_> = core
                .grants()
                .of(&Principal::User(1))
                .map(|g| g.id)
                .collect();
            for id in ids {
                core.grants_mut().revoke(id);
            }
            core.grants_mut()
                .grant(Principal::User(1), Scope::All, Privilege::View, None);
        }
        release.notify_waiters();
        let (st, hdrs, body) = stalled.await.unwrap();
        assert_eq!(st, StatusCode::OK);
        assert_eq!(hdrs[header::CACHE_CONTROL], "no-store");
        assert_eq!(body["can_manage"], false);
        assert!(body.get("revision").is_none());
        assert_eq!(body["sites"], json!([{"id": s1_id, "name": "Home"}]));
        assert_eq!(svc.events().len(), events_before);
    }

    // 3. Stall GET /api/v1/locations as global Admin; downgrade to device-scoped Admin before
    //    release -> 403 forbidden with ZERO denial logs.
    {
        let svc = MemoryLocations::new(&[DeviceId(1), DeviceId(2)]);
        let app = fixture_app(Some(Arc::new(svc.clone())));
        let release = Arc::new(Notify::new());
        let entered = Arc::new(Notify::new());
        {
            let mut st = svc.0.lock().unwrap();
            st.stall = Some(release.clone());
            st.entered_stall = Some(entered.clone());
        }
        let events_before = svc.events().len();
        let app_clone = app.clone();
        let stalled = tokio::spawn(async move {
            json_call(
                &app_clone,
                "GET",
                "/api/v1/locations",
                Some("admin-user"),
                None,
            )
            .await
        });
        entered.notified().await;

        {
            let mut core = app.core.lock().unwrap();
            let ids: Vec<_> = core
                .grants()
                .of(&Principal::User(1))
                .map(|g| g.id)
                .collect();
            for id in ids {
                core.grants_mut().revoke(id);
            }
            core.grants_mut().grant(
                Principal::User(1),
                Scope::Device(DeviceId(1)),
                Privilege::Admin,
                None,
            );
        }
        release.notify_waiters();
        let (st, hdrs, err) = stalled.await.unwrap();
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert_eq!(hdrs[header::CACHE_CONTROL], "no-store");
        assert_eq!(err["code"], "forbidden");
        assert_eq!(svc.events().len(), events_before);
    }

    // 4. Hardening on GET /api/v1/locations/audit: stall audit read, downgrade/revoke Admin
    //    before release -> 403 forbidden + exactly ONE sanitized `read_audit` denial logged!
    {
        let svc = MemoryLocations::new(&[DeviceId(1), DeviceId(2)]);
        let app = fixture_app(Some(Arc::new(svc.clone())));
        let _ = json_call(
            &app,
            "POST",
            "/api/v1/locations",
            Some("admin-user"),
            Some(json!({"op":"create_site","revision":0,"name":"Secret History"})),
        )
        .await;
        let release = Arc::new(Notify::new());
        let entered = Arc::new(Notify::new());
        {
            let mut st = svc.0.lock().unwrap();
            st.stall = Some(release.clone());
            st.entered_stall = Some(entered.clone());
        }
        let events_before = svc.events().len();
        let app_clone = app.clone();
        let stalled = tokio::spawn(async move {
            json_call(
                &app_clone,
                "GET",
                "/api/v1/locations/audit",
                Some("admin-user"),
                None,
            )
            .await
        });
        entered.notified().await;

        {
            let mut core = app.core.lock().unwrap();
            let ids: Vec<_> = core
                .grants()
                .of(&Principal::User(1))
                .map(|g| g.id)
                .collect();
            for id in ids {
                core.grants_mut().revoke(id);
            }
            // Downgrade to reader: still NOT allowed to read audit!
            core.grants_mut()
                .grant(Principal::User(1), Scope::All, Privilege::View, None);
        }
        release.notify_waiters();
        let (st, hdrs, err) = stalled.await.unwrap();
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert_eq!(hdrs[header::CACHE_CONTROL], "no-store");
        assert_eq!(err["code"], "forbidden");
        let events = svc.events();
        assert_eq!(events.len(), events_before + 1);
        let last = events.last().unwrap();
        assert_eq!(last.outcome, "denied");
        assert_eq!(last.op, "read_audit");
        assert_eq!(last.reason.as_deref(), Some("forbidden"));
        assert!(
            last.revision.is_none()
                && last.target.is_none()
                && last.before.is_none()
                && last.after.is_none()
        );
    }
}

#[tokio::test]
async fn existing_endpoints_byte_preserved() {
    // A7: fixed-input byte comparisons preserve /devices, /devices/1, /audit, /telemetry.
    let baseline = fixture_app(None);
    let svc = MemoryLocations::new(&[DeviceId(1), DeviceId(2)]);
    let with_loc = fixture_app(Some(Arc::new(svc)));

    // Mutate locations on `with_loc`: create site + room + place device 1.
    assert_eq!(
        json_call(
            &with_loc,
            "POST",
            "/api/v1/locations",
            Some("admin-user"),
            Some(json!({"op":"create_site","revision":0,"name":"Home"})),
        )
        .await
        .0,
        StatusCode::CREATED
    );
    assert_eq!(
        json_call(
            &with_loc,
            "POST",
            "/api/v1/locations",
            Some("admin-user"),
            Some(json!({"op":"create_room","revision":1,"site_id":1,"name":"Study"})),
        )
        .await
        .0,
        StatusCode::CREATED
    );
    assert_eq!(
        json_call(
            &with_loc,
            "POST",
            "/api/v1/locations",
            Some("admin-user"),
            Some(json!({"op":"place","revision":2,"device_id":1,"site_id":1,"room_id":1})),
        )
        .await
        .0,
        StatusCode::OK
    );

    for path in [
        "/api/v1/devices",
        "/api/v1/devices/1",
        "/api/v1/audit",
        "/api/v1/devices/1/telemetry?from=0&to=10000&buckets=2",
    ] {
        let (st_a, _, bytes_a) =
            raw_call(&baseline, "GET", path, Some("admin-user"), None, None).await;
        let (st_b, _, bytes_b) =
            raw_call(&with_loc, "GET", path, Some("admin-user"), None, None).await;
        assert_eq!(st_a, StatusCode::OK, "{path}");
        assert_eq!(st_a, st_b, "{path}");
        assert_eq!(
            bytes_a, bytes_b,
            "response bytes changed for {path} after adding locations"
        );
    }
}

// ============================================================================
// Penatia #21: C1–C5 HTTP contract, compatibility, validation & authorization
// ============================================================================

fn build_p21_fixture() -> (App, Arc<Mutex<Core>>, MemoryLocations) {
    let svc = MemoryLocations::new(&[DeviceId(1), DeviceId(2)]);
    let app = fixture_app(Some(Arc::new(svc.clone())));
    let core = app.core.clone();
    (app, core, svc)
}

#[tokio::test]
async fn compatibility_legacy_shapes_and_audit_without_next_before() {
    let (app, _core, _svc) = build_p21_fixture();

    // Seed site, room, placement using legacy ops.
    let (st, _, body) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"create_site","revision":0,"name":"Home"})),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(body, json!({"revision":1,"changed":true,"id":1}));

    let (st, _, body) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"create_room","revision":1,"site_id":1,"name":"Study"})),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(body, json!({"revision":2,"changed":true,"id":1}));

    let (st, _, body) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"place","revision":2,"device_id":1,"site_id":1,"room_id":1})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, json!({"revision":3,"changed":true,"id":1}));

    // Exercise the remaining 4 legacy POST ops (rename_site, rename_room, delete_room, delete_site)
    // and assert their literal golden response bodies.
    let (st, _, body) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"create_site","revision":3,"name":"Temp Site"})),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(body, json!({"revision":4,"changed":true,"id":2}));

    let (st, _, body) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"rename_site","revision":4,"site_id":2,"name":"Temp Site Renamed"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, json!({"revision":5,"changed":true,"id":2}));

    let (st, _, body) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"create_room","revision":5,"site_id":2,"name":"Temp Room"})),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(body, json!({"revision":6,"changed":true,"id":2}));

    let (st, _, body) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"rename_room","revision":6,"room_id":2,"name":"Temp Room Renamed"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, json!({"revision":7,"changed":true,"id":2}));

    let (st, _, body) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"delete_room","revision":7,"room_id":2})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, json!({"revision":8,"changed":true,"id":2}));

    let (st, _, body) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"delete_site","revision":8,"site_id":2})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, json!({"revision":9,"changed":true,"id":2}));

    // Literal golden body for GET /api/v1/devices (proves no placement fields leaked into /devices).
    let (st, _, devs_body) =
        json_call(&app, "GET", "/api/v1/devices", Some("admin-user"), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        devs_body,
        json!({
            "devices": [
                {
                    "id": 1,
                    "plugin": "test",
                    "name": "Living AC",
                    "vendor": null,
                    "model": null,
                    "lifecycle": "ready",
                    "availability": "unknown",
                    "endpoints": [
                        {
                            "number": 1,
                            "device_type": null,
                            "label": "ac",
                            "capabilities": [
                                {
                                    "id": "0x0201/0x0011",
                                    "type": "float",
                                    "unit": "°C",
                                    "min": null,
                                    "max": null,
                                    "writable": true,
                                    "nullable": false,
                                    "can_set": true,
                                    "label": null,
                                    "choices": [],
                                    "fidelity": "assumed",
                                    "value": 24.0,
                                    "reported": 24.0,
                                    "reported_at": 1,
                                    "desired": null,
                                    "pending": false
                                },
                                {
                                    "id": "0x0402/0x0000",
                                    "type": "float",
                                    "unit": "°C",
                                    "min": null,
                                    "max": null,
                                    "writable": false,
                                    "nullable": false,
                                    "can_set": false,
                                    "label": null,
                                    "choices": [],
                                    "fidelity": "reported",
                                    "value": 25.5,
                                    "reported": 25.5,
                                    "reported_at": 1,
                                    "desired": null,
                                    "pending": false
                                }
                            ]
                        }
                    ]
                },
                {
                    "id": 2,
                    "plugin": "test",
                    "name": "Office AC",
                    "vendor": null,
                    "model": null,
                    "lifecycle": "ready",
                    "availability": "unknown",
                    "endpoints": [
                        {
                            "number": 1,
                            "device_type": null,
                            "label": "ac",
                            "capabilities": [
                                {
                                    "id": "0x0201/0x0011",
                                    "type": "float",
                                    "unit": "°C",
                                    "min": null,
                                    "max": null,
                                    "writable": true,
                                    "nullable": false,
                                    "can_set": true,
                                    "label": null,
                                    "choices": [],
                                    "fidelity": "assumed",
                                    "value": 24.0,
                                    "reported": 24.0,
                                    "reported_at": 1,
                                    "desired": null,
                                    "pending": false
                                },
                                {
                                    "id": "0x0402/0x0000",
                                    "type": "float",
                                    "unit": "°C",
                                    "min": null,
                                    "max": null,
                                    "writable": false,
                                    "nullable": false,
                                    "can_set": false,
                                    "label": null,
                                    "choices": [],
                                    "fidelity": "reported",
                                    "value": 25.5,
                                    "reported": 25.5,
                                    "reported_at": 1,
                                    "desired": null,
                                    "pending": false
                                }
                            ]
                        }
                    ]
                }
            ]
        })
    );

    // GET /api/v1/locations golden shape for admin and reader (no extra keys).
    let (st, _, loc_admin) =
        json_call(&app, "GET", "/api/v1/locations", Some("admin-user"), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        loc_admin,
        json!({
            "can_manage": true,
            "revision": 9,
            "sites": [{"id": 1, "name": "Home"}],
            "rooms": [{"id": 1, "site_id": 1, "name": "Study"}],
            "placements": [
                {"device_id": 1, "site_id": 1, "room_id": 1},
                {"device_id": 2, "site_id": null, "room_id": null},
            ],
        })
    );

    let (st, _, loc_reader) =
        json_call(&app, "GET", "/api/v1/locations", Some("view-user"), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        loc_reader,
        json!({
            "can_manage": false,
            "sites": [{"id": 1, "name": "Home"}],
            "rooms": [{"id": 1, "site_id": 1, "name": "Study"}],
            "placements": [
                {"device_id": 1, "site_id": 1, "room_id": 1},
                {"device_id": 2, "site_id": null, "room_id": null},
            ],
        })
    );

    // Literal golden body for the legacy audit `?limit=5`: five events, nothing beside
    // `events` (no `next_before`), and no field added to or missing from an event.
    let (st, _, audit_legacy) = json_call(
        &app,
        "GET",
        "/api/v1/locations/audit?limit=5",
        Some("admin-user"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        audit_legacy,
        json!({
            "events": [
                {"seq": 9, "at": 1800000000009_i64, "principal": "user:1", "outcome": "changed", "op": "delete_site", "revision": 9, "target": {"id": 2, "kind": "site"}, "before": {"room": null, "site": {"id": 2, "name": "Temp Site Renamed"}}, "after": null, "reason": null},
                {"seq": 8, "at": 1800000000008_i64, "principal": "user:1", "outcome": "changed", "op": "delete_room", "revision": 8, "target": {"id": 2, "kind": "room"}, "before": {"room": {"id": 2, "name": "Temp Room Renamed"}, "site": {"id": 2, "name": "Temp Site Renamed"}}, "after": null, "reason": null},
                {"seq": 7, "at": 1800000000007_i64, "principal": "user:1", "outcome": "changed", "op": "rename_room", "revision": 7, "target": {"id": 2, "kind": "room"}, "before": {"room": {"id": 2, "name": "Temp Room"}, "site": {"id": 2, "name": "Temp Site Renamed"}}, "after": {"room": {"id": 2, "name": "Temp Room Renamed"}, "site": {"id": 2, "name": "Temp Site Renamed"}}, "reason": null},
                {"seq": 6, "at": 1800000000006_i64, "principal": "user:1", "outcome": "changed", "op": "create_room", "revision": 6, "target": {"id": 2, "kind": "room"}, "before": null, "after": {"room": {"id": 2, "name": "Temp Room"}, "site": {"id": 2, "name": "Temp Site Renamed"}}, "reason": null},
                {"seq": 5, "at": 1800000000005_i64, "principal": "user:1", "outcome": "changed", "op": "rename_site", "revision": 5, "target": {"id": 2, "kind": "site"}, "before": {"room": null, "site": {"id": 2, "name": "Temp Site"}}, "after": {"room": null, "site": {"id": 2, "name": "Temp Site Renamed"}}, "reason": null}
            ]
        })
    );

    // Extended audit `?after=0&limit=2` returns exact event payloads and `next_before`.
    let (st, _, audit_ext) = json_call(
        &app,
        "GET",
        "/api/v1/locations/audit?after=0&limit=2",
        Some("admin-user"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(audit_ext["next_before"], 8);
    let ext_evs = audit_ext["events"].as_array().unwrap();
    assert_eq!(ext_evs.len(), 2);
    assert_eq!(ext_evs[0]["seq"], 9);
    assert_eq!(ext_evs[0]["op"], "delete_site");
    assert_eq!(ext_evs[1]["seq"], 8);
    assert_eq!(ext_evs[1]["op"], "delete_room");
    assert_eq!(ext_evs[1]["target"], json!({"kind": "room", "id": 2}));
    assert_eq!(
        ext_evs[1]["before"],
        json!({"site": {"id": 2, "name": "Temp Site Renamed"}, "room": {"id": 2, "name": "Temp Room Renamed"}})
    );
    assert!(ext_evs[1]["after"].is_null());

    // Unknown audit key -> 400.
    let (st, _, err) = json_call(
        &app,
        "GET",
        "/api/v1/locations/audit?bogus=1",
        Some("admin-user"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(err["code"], "bad_request");
}

#[tokio::test]
async fn place_many_validation_matrix_and_authorization() {
    let (app, _core, svc) = build_p21_fixture();
    // Create 2 sites and 2 rooms.
    json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"create_site","revision":0,"name":"Home"})),
    )
    .await;
    json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"create_site","revision":1,"name":"Office"})),
    )
    .await;
    json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"create_room","revision":2,"site_id":1,"name":"Study"})),
    )
    .await;
    json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"create_room","revision":3,"site_id":2,"name":"Lab"})),
    )
    .await;

    // 0 entries -> 400
    let (st, _, body) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"place_many","revision":4,"placements":[]})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "bad_request");

    // 65 entries -> 400
    let entries_65: Vec<Json_> = (1..=65)
        .map(|id| json!({"device_id":id,"site_id":1,"room_id":null}))
        .collect();
    let (st, _, body) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({"op":"place_many","revision":4,"placements":entries_65})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "bad_request");

    // Duplicate device_id -> 400
    let (st, _, body) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({
            "op":"place_many","revision":4,
            "placements":[
                {"device_id":1,"site_id":1,"room_id":null},
                {"device_id":1,"site_id":2,"room_id":null}
            ]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "bad_request");

    // Room without site -> 422
    let (st, _, body) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({
            "op":"place_many","revision":4,
            "placements":[{"device_id":1,"site_id":null,"room_id":1}]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["code"], "room_not_in_site");

    // Room of another site -> 422
    let (st, _, body) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({
            "op":"place_many","revision":4,
            "placements":[
                {"device_id":1,"site_id":1,"room_id":1},
                {"device_id":2,"site_id":1,"room_id":2}
            ]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["code"], "room_not_in_site");

    // Unknown / not-visible device -> 404, nothing changes
    let (st, _, body) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({
            "op":"place_many","revision":4,
            "placements":[
                {"device_id":1,"site_id":1,"room_id":1},
                {"device_id":999,"site_id":1,"room_id":1}
            ]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "not_found");
    assert_eq!(svc.0.lock().unwrap().revision, 4);

    // Registration pending -> 409 registration_pending
    svc.0.lock().unwrap().pending_devices.push(DeviceId(2));
    let (st, _, body) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({
            "op":"place_many","revision":4,
            "placements":[{"device_id":2,"site_id":1,"room_id":1}]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(body["code"], "registration_pending");
    svc.0.lock().unwrap().pending_devices.clear();

    // Non-admin place_many -> 403 and denial row recorded
    let denials_before = svc
        .events()
        .iter()
        .filter(|e| e.outcome == "denied")
        .count();
    let (st, _, body) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("view-user"),
        Some(json!({
            "op":"place_many","revision":4,
            "placements":[{"device_id":1,"site_id":1,"room_id":1}]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(body["code"], "forbidden");
    let denials_after = svc
        .events()
        .iter()
        .filter(|e| e.outcome == "denied" && e.op == "change_locations")
        .count();
    assert_eq!(denials_after, denials_before + 1);

    // Valid place_many moving both devices -> 200 with consecutive revisions, moved[], unchanged[]
    let (st, _, body) = json_call(
        &app,
        "POST",
        "/api/v1/locations",
        Some("admin-user"),
        Some(json!({
            "op":"place_many","revision":4,
            "placements":[
                {"device_id":2,"site_id":2,"room_id":2},
                {"device_id":1,"site_id":1,"room_id":1}
            ]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        body,
        json!({
            "revision": 6,
            "changed": true,
            "id": 1,
            "moved": [
                {"device_id": 1, "from": {"site_id": null, "room_id": null}},
                {"device_id": 2, "from": {"site_id": null, "room_id": null}}
            ],
            "unchanged": []
        })
    );
}

#[tokio::test]
async fn c1_c2_c3_authorization_matrix_pagination_and_revocation_recheck() {
    let (app, core, svc) = build_p21_fixture();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let t_past = now_ms - 60_000;

    // 1. Agent, device-scoped user, and expired-grant user all get 403 on C1 and C2.
    for token in ["admin-agent", "scoped-user", "expired-user"] {
        let (st, _, body) = json_call(
            &app,
            "GET",
            "/api/v1/locations/placements?device_id=1",
            Some(token),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "C1 {token}");
        assert_eq!(body["code"], "forbidden");

        let (st, _, body) = json_call(
            &app,
            "GET",
            &format!("/api/v1/locations/telemetry?place=1&capabilities=0x0402/0x0000&at={t_past}"),
            Some(token),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "C2 {token}");
        assert_eq!(body["code"], "forbidden");
    }

    // 2. Bucket and point keys mixed -> 400; future `at` -> 400; equal or descending `at` -> 400.
    for bad_q in [
        format!(
            "place=1&capabilities=0x0402/0x0000&from={}&to={}&at={t_past}",
            t_past - 3_600_000,
            t_past
        ),
        format!(
            "place=1&capabilities=0x0402/0x0000&at={}",
            now_ms + 3_600_000
        ),
        format!("place=1&capabilities=0x0402/0x0000&at={t_past},{t_past}"),
        format!(
            "place=1&capabilities=0x0402/0x0000&at={t_past},{}",
            t_past - 60_000
        ),
        "place=1&from=1000&to=2000".to_owned(),
    ] {
        let (st, _, body) = json_call(
            &app,
            "GET",
            &format!("/api/v1/locations/telemetry?{bad_q}"),
            Some("admin-user"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "bad query {bad_q}");
        assert_eq!(body["code"], "bad_request");
    }

    // 3. C1: Admin sees retired spans and revisions; Reader sees no revisions, no retired spans, no place occupancy.
    svc.0.lock().unwrap().canned_placements = Some(Ok(PlacementsResult {
        known_since: 1_000,
        from: 1_000,
        to: 5_000,
        spans: vec![
            penatia_app_http::PlacementSpan {
                device_id: DeviceId(1),
                retired: false,
                kind: penatia_app_http::PlacementSpanKind::Placed,
                site_id: Some(SiteId(1)),
                room_id: Some(RoomId(1)),
                from: 2_000,
                to: None,
                since_at_least: false,
                from_revision: Some(Some(3)),
                to_revision: Some(None),
            },
            penatia_app_http::PlacementSpan {
                device_id: DeviceId(99),
                retired: true,
                kind: penatia_app_http::PlacementSpanKind::Placed,
                site_id: Some(SiteId(1)),
                room_id: Some(RoomId(1)),
                from: 1_500,
                to: Some(2_500),
                since_at_least: false,
                from_revision: Some(Some(1)),
                to_revision: Some(Some(2)),
            },
        ],
        place: Some(penatia_app_http::PlaceOccupancy {
            ever_occupied: true,
        }),
        truncated: false,
    }));

    let (st, _, admin_c1) = json_call(
        &app,
        "GET",
        "/api/v1/locations/placements?place=1/1",
        Some("admin-user"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(admin_c1["spans"].as_array().unwrap().len(), 2);
    assert_eq!(admin_c1["spans"][0]["from_revision"], 3);
    assert_eq!(admin_c1["spans"][1]["retired"], true);
    assert_eq!(admin_c1["place"]["ever_occupied"], true);

    let (st, _, reader_c1) = json_call(
        &app,
        "GET",
        "/api/v1/locations/placements?place=1/1",
        Some("view-user"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(reader_c1["spans"].as_array().unwrap().len(), 1);
    assert!(
        !reader_c1["spans"][0]
            .as_object()
            .unwrap()
            .contains_key("from_revision")
    );
    assert!(reader_c1["place"].is_null());

    // 4. Astra #9: Real 65-device HTTP pagination across page 1 (64 ordered IDs 1..=64,
    //    next_after_device = 64) and page 2 (after_device=64 -> [65], next_after_device = null)
    //    in BOTH bucket mode AND point mode!
    {
        let mut core65 = Core::in_memory();
        let mut ids65 = Vec::with_capacity(65);
        for i in 1..=65_i64 {
            let did = core65
                .declare(DeviceSpec {
                    plugin: "mock".into(),
                    key: format!("paged-{i}"),
                    name: format!("Paged {i}"),
                    model: None,
                    vendor: None,
                    endpoints: vec![EndpointSpec {
                        number: 1,
                        device_type: Some(0x0302),
                        label: "Main".into(),
                        capabilities: vec![schema(
                            TEMPERATURE,
                            Access {
                                readable: true,
                                writable: false,
                                reportable: true,
                                nullable: false,
                            },
                            Fidelity::Reported,
                        )],
                    }],
                })
                .unwrap();
            assert_eq!(did, DeviceId(i));
            core65.adopt(did).unwrap();
            ids65.push(did);
        }
        core65
            .grants_mut()
            .grant(Principal::User(1), Scope::All, Privilege::Admin, None);
        let svc65 = MemoryLocations::new(&ids65);
        {
            let mut st65 = svc65.0.lock().unwrap();
            st65.paged_bucket_devices = Some(
                ids65
                    .iter()
                    .map(|&d| PlaceBucketDevice {
                        device: d,
                        current: true,
                        retired: false,
                        visits: vec![VisitBounds {
                            from: t_past - 3_600_000,
                            to: None,
                        }],
                        unknown: vec![],
                        series: vec![],
                    })
                    .collect(),
            );
            st65.paged_point_devices = Some(
                ids65
                    .iter()
                    .map(|&d| PointMomentDevice {
                        device: d,
                        retired: false,
                        inside: Some(true),
                        visit: Some(VisitBounds {
                            from: t_past - 3_600_000,
                            to: None,
                        }),
                        readings: vec![PointReading {
                            kind: TelemetrySeriesKind::Capability,
                            endpoint: Some(1),
                            capability: "0x0402/0x0000".into(),
                            unit: Some("°C".into()),
                            value: Some(20.0 + d.0 as f64),
                            sample_at: Some(t_past),
                            age_ms: Some(0),
                            fresh: true,
                            reason: PointReadingReason::Ok,
                        }],
                    })
                    .collect(),
            );
        }
        let mut tokens65 = Tokens::new();
        tokens65.insert("admin-user", Principal::User(1));
        let app65 = App {
            core: Arc::new(Mutex::new(core65)),
            tokens: Arc::new(tokens65),
            provision: None,
            catalog: Arc::default(),
            dispatch: None,
            history: None,
            locations: Some(Arc::new(svc65.clone())),
            updates: None,
            web: None,
        };

        let expected_page1: Vec<i64> = (1..=64).collect();
        let expected_page2: Vec<i64> = vec![65];

        // Bucket mode page 1 -> 64 ordered IDs 1..=64, next_after_device = 64.
        let (st, _, bp1) = json_call(
            &app65,
            "GET",
            &format!(
                "/api/v1/locations/telemetry?place=1&capabilities=0x0402/0x0000&from={}&to={}&buckets=4",
                t_past - 3_600_000,
                t_past
            ),
            Some("admin-user"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let bp1_ids: Vec<i64> = bp1["devices"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["device"].as_i64().unwrap())
            .collect();
        assert_eq!(bp1_ids, expected_page1);
        assert_eq!(bp1["next_after_device"], 64);

        // Bucket mode page 2 -> [65], next_after_device = null.
        let (st, _, bp2) = json_call(
            &app65,
            "GET",
            &format!(
                "/api/v1/locations/telemetry?place=1&capabilities=0x0402/0x0000&from={}&to={}&buckets=4&after_device=64",
                t_past - 3_600_000,
                t_past
            ),
            Some("admin-user"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let bp2_ids: Vec<i64> = bp2["devices"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["device"].as_i64().unwrap())
            .collect();
        assert_eq!(bp2_ids, expected_page2);
        assert!(bp2["next_after_device"].is_null());
        assert_eq!(
            svc65
                .0
                .lock()
                .unwrap()
                .last_buckets_query
                .as_ref()
                .unwrap()
                .after_device,
            Some(DeviceId(64))
        );

        // Point mode page 1 -> 64 ordered IDs 1..=64, next_after_device = 64.
        let (st, _, pp1) = json_call(
            &app65,
            "GET",
            &format!("/api/v1/locations/telemetry?place=1&capabilities=0x0402/0x0000&at={t_past}"),
            Some("admin-user"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let pp1_ids: Vec<i64> = pp1["moments"][0]["devices"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["device"].as_i64().unwrap())
            .collect();
        assert_eq!(pp1_ids, expected_page1);
        assert_eq!(pp1["next_after_device"], 64);

        // Point mode page 2 -> [65], next_after_device = null.
        let (st, _, pp2) = json_call(
            &app65,
            "GET",
            &format!(
                "/api/v1/locations/telemetry?place=1&capabilities=0x0402/0x0000&at={t_past}&after_device=64"
            ),
            Some("admin-user"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let pp2_ids: Vec<i64> = pp2["moments"][0]["devices"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["device"].as_i64().unwrap())
            .collect();
        assert_eq!(pp2_ids, expected_page2);
        assert!(pp2["next_after_device"].is_null());
        assert_eq!(
            pp2["moments"][0]["devices"][0]["readings"][0]["value"],
            85.0
        );
        assert_eq!(
            svc65
                .0
                .lock()
                .unwrap()
                .last_points_query
                .as_ref()
                .unwrap()
                .after_device,
            Some(DeviceId(64))
        );
    }

    // 5. C3: Device measurements returns reported stats and leaves assumed uncounted; invisible device -> 404.
    svc.0.lock().unwrap().canned_measurements = Some(Ok(vec![MeasurementStats {
        series: SeriesId(2),
        first_at: Some(1_000),
        last_at: Some(2_000),
        samples: 42,
    }]));
    let (st, _, meas) = json_call(
        &app,
        "GET",
        "/api/v1/devices/1/measurements?from=500&to=5000",
        Some("scoped-user"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(meas["device"], 1);
    let mlist = meas["measurements"].as_array().unwrap();
    assert_eq!(mlist.len(), 2); // temperature (reported) + setpoint (assumed)
    let temp_m = mlist
        .iter()
        .find(|m| m["capability"] == "0x0402/0x0000")
        .unwrap();
    assert_eq!(temp_m["fidelity"], "reported");
    assert_eq!(temp_m["samples"], 42);
    assert_eq!(temp_m["first_at"], 1_000);
    let sp_m = mlist
        .iter()
        .find(|m| m["capability"] == "0x0201/0x0011")
        .unwrap();
    assert_eq!(sp_m["fidelity"], "assumed");
    assert_eq!(sp_m["samples"], 0);
    assert!(sp_m["first_at"].is_null());

    // Device 2 is invisible to scoped-user -> 404.
    let (st, _, _) = json_call(
        &app,
        "GET",
        "/api/v1/devices/2/measurements",
        Some("scoped-user"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // 5b. Finding #6d: Declare a genuinely non-readable capability (`readable: false`) on a
    //     device in Core and verify it is omitted from C3, excluded from C2 allowed_active_caps,
    //     and filtered out by C2 post-read intersection.
    let write_only_cap = CapabilityId::extension("x.secret.write-only").unwrap();
    let dev3_id = {
        let mut c = core.lock().unwrap();
        let dev3 = c
            .declare(DeviceSpec {
                plugin: "test".into(),
                key: "ac3".into(),
                name: "WriteOnly AC".into(),
                vendor: None,
                model: None,
                endpoints: vec![EndpointSpec {
                    number: 1,
                    device_type: None,
                    label: "ac".into(),
                    capabilities: vec![
                        schema(TEMPERATURE, Access::READ, Fidelity::Reported),
                        schema(
                            write_only_cap.clone(),
                            Access {
                                readable: false,
                                writable: true,
                                reportable: false,
                                nullable: false,
                            },
                            Fidelity::Reported,
                        ),
                    ],
                }],
            })
            .unwrap();
        c.adopt(dev3).unwrap();
        dev3
    };
    let dev3_temp_series = {
        let c = core.lock().unwrap();
        c.registry().device(dev3_id).unwrap().endpoints[0].capabilities[0].series
    };
    svc.0.lock().unwrap().canned_measurements = Some(Ok(vec![MeasurementStats {
        series: dev3_temp_series,
        first_at: Some(t_past - 1_000),
        last_at: Some(t_past),
        samples: 3,
    }]));
    let (st, _, meas3) = json_call(
        &app,
        "GET",
        &format!(
            "/api/v1/devices/{}/measurements?from={}&to={}",
            dev3_id.0,
            t_past - 3_600_000,
            t_past
        ),
        Some("admin-user"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let m3_list = meas3["measurements"].as_array().unwrap();
    assert_eq!(m3_list.len(), 1);
    assert_eq!(m3_list[0]["capability"], "0x0402/0x0000");

    svc.0.lock().unwrap().canned_points = Some(Ok(PlacePointsResult {
        place: "1/1".into(),
        max_age_ms: 900_000,
        moments: vec![penatia_app_http::PointMoment {
            at: t_past,
            devices: vec![penatia_app_http::PointMomentDevice {
                device: dev3_id,
                retired: false,
                inside: Some(true),
                visit: Some(penatia_app_http::VisitBounds {
                    from: t_past - 60_000,
                    to: None,
                }),
                readings: vec![
                    penatia_app_http::PointReading {
                        kind: penatia_app_http::TelemetrySeriesKind::Capability,
                        endpoint: Some(1),
                        capability: "0x0402/0x0000".into(),
                        unit: Some("°C".into()),
                        value: Some(25.5),
                        sample_at: Some(t_past),
                        age_ms: Some(0),
                        fresh: true,
                        reason: penatia_app_http::PointReadingReason::Ok,
                    },
                    penatia_app_http::PointReading {
                        kind: penatia_app_http::TelemetrySeriesKind::Capability,
                        endpoint: Some(1),
                        capability: "x.secret.write-only".into(),
                        unit: None,
                        value: Some(1.0),
                        sample_at: Some(t_past),
                        age_ms: Some(0),
                        fresh: true,
                        reason: penatia_app_http::PointReadingReason::Ok,
                    },
                ],
            }],
        }],
        next_after_device: None,
    }));
    let (st, _, pts_r) = json_call(
        &app,
        "GET",
        &format!(
            "/api/v1/locations/telemetry?place=1/1&capabilities=0x0402/0x0000,x.secret.write-only&at={t_past}"
        ),
        Some("view-user"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let readings = pts_r["moments"][0]["devices"][0]["readings"]
        .as_array()
        .unwrap();
    assert_eq!(readings.len(), 1);
    assert_eq!(readings[0]["capability"], "0x0402/0x0000");

    // 6. Finding #6g: Access revoked between the read and the response on C1, C2 bucket,
    //    C2 point (all 403 forbidden), and C3 (404 not_found)!
    svc.0.lock().unwrap().canned_measurements = Some(Ok(vec![MeasurementStats {
        series: SeriesId(2),
        first_at: Some(t_past - 1_000),
        last_at: Some(t_past),
        samples: 5,
    }]));
    for (label, path, expected_status, expected_code) in [
        (
            "C1",
            "/api/v1/locations/placements?place=1/1".to_owned(),
            StatusCode::FORBIDDEN,
            "forbidden",
        ),
        (
            "C2-buckets",
            format!(
                "/api/v1/locations/telemetry?place=1/1&capabilities=0x0402/0x0000&from={}&to={}&buckets=4",
                t_past - 3_600_000,
                t_past
            ),
            StatusCode::FORBIDDEN,
            "forbidden",
        ),
        (
            "C2-points",
            format!("/api/v1/locations/telemetry?place=1/1&capabilities=0x0402/0x0000&at={t_past}"),
            StatusCode::FORBIDDEN,
            "forbidden",
        ),
        (
            "C3",
            format!(
                "/api/v1/devices/1/measurements?from={}&to={}",
                t_past - 3_600_000,
                t_past
            ),
            StatusCode::NOT_FOUND,
            "not_found",
        ),
    ] {
        // Restore User(2) global View grant before each sub-case.
        {
            let mut c = core.lock().unwrap();
            let ids: Vec<_> = c.grants().of(&Principal::User(2)).map(|g| g.id).collect();
            for gid in ids {
                c.grants_mut().revoke(gid);
            }
            c.grants_mut()
                .grant(Principal::User(2), Scope::All, Privilege::View, None);
        }
        let stall = Arc::new(Notify::new());
        let entered = Arc::new(Notify::new());
        {
            let mut st_lock = svc.0.lock().unwrap();
            st_lock.stall = Some(stall.clone());
            st_lock.entered_stall = Some(entered.clone());
        }
        let app_clone = app.clone();
        let req_task = tokio::spawn(async move {
            json_call(&app_clone, "GET", &path, Some("view-user"), None).await
        });
        entered.notified().await;
        // Revoke view-user's grant while the store read is in flight!
        {
            let mut c = core.lock().unwrap();
            let ids: Vec<_> = c.grants().of(&Principal::User(2)).map(|g| g.id).collect();
            for gid in ids {
                c.grants_mut().revoke(gid);
            }
        }
        stall.notify_one();
        let (st, _, body) = req_task.await.unwrap();
        assert_eq!(st, expected_status, "revocation recheck {label}");
        assert_eq!(body["code"], expected_code, "revocation recheck {label}");
    }
}

#[tokio::test]
async fn c3_range_limit_legacy_audit_errors_and_demotion_fail_closed() {
    let (app, core, svc) = build_p21_fixture();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let t_past = now_ms - 60_000;
    let span_31d: i64 = 31 * 24 * 60 * 60 * 1000;

    // Finding #2: C3 rejects ranges longer than 31 days with exact error text; accepts exact 31 days.
    let (st, _, err) = json_call(
        &app,
        "GET",
        &format!("/api/v1/devices/1/measurements?from=0&to={}", span_31d + 1),
        Some("admin-user"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(err["code"], "bad_request");
    assert_eq!(err["error"], "the range is longer than 31 days");

    svc.0.lock().unwrap().canned_measurements = Some(Ok(vec![MeasurementStats {
        series: SeriesId(2),
        first_at: Some(0),
        last_at: Some(1_000),
        samples: 1,
    }]));
    let (st, _, _) = json_call(
        &app,
        "GET",
        &format!("/api/v1/devices/1/measurements?from=0&to={span_31d}"),
        Some("admin-user"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Finding #3: Legacy audit `?limit=` error texts match base parse_audit_limit exactly.
    for (q, expected_err) in [
        ("limit=0", "`limit` must be between 1 and 100"),
        ("limit=101", "`limit` must be between 1 and 100"),
        (
            "limit=abc",
            "`limit` must be a decimal integer between 1 and 100",
        ),
    ] {
        let (st, _, err) = json_call(
            &app,
            "GET",
            &format!("/api/v1/locations/audit?{q}"),
            Some("admin-user"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{q}");
        assert_eq!(err["code"], "bad_request", "{q}");
        assert_eq!(err["error"], expected_err, "{q}");
    }

    // Astra #1 & Fable 7.1: Admin -> Reader demotion while C1, C2 bucket, or C2 point read is
    // in flight MUST discard the Admin projection and recompute under the Reader projection:
    //   a) Hidden place -> 404 not_found (all three routes!)
    //   b) Visible place -> 200 OK with Reader-redacted `unknown` span, no revisions, place: null!
    {
        let mut st_lock = svc.0.lock().unwrap();
        st_lock.canned_placements = Some(Ok(PlacementsResult {
            known_since: 1_000,
            from: 1_000,
            to: t_past,
            spans: vec![penatia_app_http::PlacementSpan {
                device_id: DeviceId(1),
                retired: false,
                kind: penatia_app_http::PlacementSpanKind::Placed,
                site_id: Some(SiteId(1)),
                room_id: Some(RoomId(1)),
                from: 2_000,
                to: None,
                since_at_least: false,
                from_revision: Some(Some(1)),
                to_revision: Some(None),
            }],
            place: Some(penatia_app_http::PlaceOccupancy {
                ever_occupied: true,
            }),
            truncated: false,
        }));
        st_lock.reader_canned_placements = Some(Err(LocationServiceError::NotFound(
            "place not found".into(),
        )));
        st_lock.canned_buckets = Some(Ok(PlaceBucketsResult {
            place: "1/1".into(),
            from: t_past - 3_600_000,
            to: t_past,
            bucket_ms: 900_000.0,
            devices: vec![],
            next_after_device: None,
        }));
        st_lock.reader_canned_buckets = Some(Err(LocationServiceError::NotFound(
            "place not found".into(),
        )));
        st_lock.canned_points = Some(Ok(PlacePointsResult {
            place: "1/1".into(),
            max_age_ms: 900_000,
            moments: vec![],
            next_after_device: None,
        }));
        st_lock.reader_canned_points = Some(Err(LocationServiceError::NotFound(
            "place not found".into(),
        )));
    }
    for (label, path) in [
        (
            "C1-hidden",
            "/api/v1/locations/placements?place=1/1".to_owned(),
        ),
        (
            "C2-buckets-hidden",
            format!(
                "/api/v1/locations/telemetry?place=1/1&capabilities=0x0402/0x0000&from={}&to={}&buckets=4",
                t_past - 3_600_000,
                t_past
            ),
        ),
        (
            "C2-points-hidden",
            format!("/api/v1/locations/telemetry?place=1/1&capabilities=0x0402/0x0000&at={t_past}"),
        ),
    ] {
        // Restore User(1) Admin before each sub-case.
        {
            let mut c = core.lock().unwrap();
            let ids: Vec<_> = c.grants().of(&Principal::User(1)).map(|g| g.id).collect();
            for gid in ids {
                c.grants_mut().revoke(gid);
            }
            c.grants_mut()
                .grant(Principal::User(1), Scope::All, Privilege::Admin, None);
        }
        let stall = Arc::new(Notify::new());
        let entered = Arc::new(Notify::new());
        {
            let mut st_lock = svc.0.lock().unwrap();
            st_lock.stall = Some(stall.clone());
            st_lock.entered_stall = Some(entered.clone());
        }
        let app_clone = app.clone();
        let req_task = tokio::spawn(async move {
            json_call(&app_clone, "GET", &path, Some("admin-user"), None).await
        });
        entered.notified().await;
        {
            let mut c = core.lock().unwrap();
            let ids: Vec<_> = c.grants().of(&Principal::User(1)).map(|g| g.id).collect();
            for gid in ids {
                c.grants_mut().revoke(gid);
            }
            c.grants_mut()
                .grant(Principal::User(1), Scope::All, Privilege::View, None);
        }
        stall.notify_one();
        let (st, _, err) = req_task.await.unwrap();
        assert_eq!(st, StatusCode::NOT_FOUND, "demotion hidden {label}");
        assert_eq!(err["code"], "not_found", "demotion hidden {label}");
    }

    // Now test Admin -> Reader demotion on a VISIBLE place: recomputed Reader result has
    // `unknown` redacted span, no revisions, and `place: null` (Admin Study span discarded!).
    {
        let mut c = core.lock().unwrap();
        let ids: Vec<_> = c.grants().of(&Principal::User(1)).map(|g| g.id).collect();
        for gid in ids {
            c.grants_mut().revoke(gid);
        }
        c.grants_mut()
            .grant(Principal::User(1), Scope::All, Privilege::Admin, None);
    }
    let stall = Arc::new(Notify::new());
    let entered = Arc::new(Notify::new());
    {
        let mut st_lock = svc.0.lock().unwrap();
        st_lock.stall = Some(stall.clone());
        st_lock.entered_stall = Some(entered.clone());
        st_lock.reader_canned_placements = Some(Ok(PlacementsResult {
            known_since: 1_000,
            from: 1_000,
            to: t_past,
            spans: vec![penatia_app_http::PlacementSpan {
                device_id: DeviceId(1),
                retired: false,
                kind: penatia_app_http::PlacementSpanKind::Unknown,
                site_id: None,
                room_id: None,
                from: 2_000,
                to: Some(3_000),
                since_at_least: false,
                from_revision: None,
                to_revision: None,
            }],
            place: None,
            truncated: false,
        }));
    }
    let app_clone = app.clone();
    let req_task = tokio::spawn(async move {
        json_call(
            &app_clone,
            "GET",
            "/api/v1/locations/placements?device_id=1",
            Some("admin-user"),
            None,
        )
        .await
    });
    entered.notified().await;
    {
        let mut c = core.lock().unwrap();
        let ids: Vec<_> = c.grants().of(&Principal::User(1)).map(|g| g.id).collect();
        for gid in ids {
            c.grants_mut().revoke(gid);
        }
        c.grants_mut()
            .grant(Principal::User(1), Scope::All, Privilege::View, None);
    }
    stall.notify_one();
    let (st, _, body) = req_task.await.unwrap();
    assert_eq!(st, StatusCode::OK, "demotion visible place: {body}");
    assert!(body["place"].is_null());
    assert_eq!(body["spans"][0]["kind"], "unknown");
    assert!(body["spans"][0]["site_id"].is_null());
    assert!(
        body["spans"][0]
            .as_object()
            .unwrap()
            .get("from_revision")
            .is_none()
    );
    // Fable R2-4: Also verify visible-place Admin -> Reader demotion recompute on C2 buckets
    // and C2 points, AND the second-shrink 403 fail-closed branch on C1, C2 buckets, and C2 points!
    {
        let mut st_lock = svc.0.lock().unwrap();
        st_lock.reader_canned_buckets = Some(Ok(PlaceBucketsResult {
            place: "1/2".into(),
            from: t_past - 3_600_000,
            to: t_past,
            bucket_ms: 900_000.0,
            devices: vec![PlaceBucketDevice {
                device: DeviceId(1),
                current: true,
                retired: false,
                visits: vec![],
                unknown: vec![UnknownBounds {
                    from: t_past - 3_600_000,
                    to: t_past - 1_800_000,
                }],
                series: vec![],
            }],
            next_after_device: None,
        }));
        st_lock.reader_canned_points = Some(Ok(PlacePointsResult {
            place: "1/2".into(),
            max_age_ms: 900_000,
            moments: vec![PointMoment {
                at: t_past,
                devices: vec![PointMomentDevice {
                    device: DeviceId(1),
                    retired: false,
                    inside: None,
                    visit: None,
                    readings: vec![PointReading {
                        kind: TelemetrySeriesKind::Capability,
                        endpoint: None,
                        capability: "0x0402/0x0000".into(),
                        unit: None,
                        value: None,
                        sample_at: None,
                        age_ms: None,
                        fresh: false,
                        reason: PointReadingReason::Unknown,
                    }],
                }],
            }],
            next_after_device: None,
        }));
    }

    for (label, path, is_buckets) in [
        (
            "C2-buckets-visible",
            format!(
                "/api/v1/locations/telemetry?place=1/2&capabilities=0x0402/0x0000&from={}&to={}&buckets=4",
                t_past - 3_600_000,
                t_past
            ),
            true,
        ),
        (
            "C2-points-visible",
            format!("/api/v1/locations/telemetry?place=1/2&capabilities=0x0402/0x0000&at={t_past}"),
            false,
        ),
    ] {
        {
            let mut c = core.lock().unwrap();
            let ids: Vec<_> = c.grants().of(&Principal::User(1)).map(|g| g.id).collect();
            for gid in ids {
                c.grants_mut().revoke(gid);
            }
            c.grants_mut()
                .grant(Principal::User(1), Scope::All, Privilege::Admin, None);
        }
        let stall = Arc::new(Notify::new());
        let entered = Arc::new(Notify::new());
        svc.0
            .lock()
            .unwrap()
            .stalls
            .push_back((stall.clone(), entered.clone()));
        let app_clone = app.clone();
        let req_task = tokio::spawn(async move {
            json_call(&app_clone, "GET", &path, Some("admin-user"), None).await
        });
        entered.notified().await;
        {
            let mut c = core.lock().unwrap();
            let ids: Vec<_> = c.grants().of(&Principal::User(1)).map(|g| g.id).collect();
            for gid in ids {
                c.grants_mut().revoke(gid);
            }
            c.grants_mut()
                .grant(Principal::User(1), Scope::All, Privilege::View, None);
        }
        stall.notify_one();
        let (st, _, body) = req_task.await.unwrap();
        assert_eq!(st, StatusCode::OK, "demotion visible {label}: {body}");
        if is_buckets {
            assert_eq!(body["devices"][0]["unknown"][0]["from"], t_past - 3_600_000);
            assert_eq!(body["devices"][0]["unknown"][0]["to"], t_past - 1_800_000);
        } else {
            assert!(body["moments"][0]["devices"][0]["inside"].is_null());
            assert_eq!(
                body["moments"][0]["devices"][0]["readings"][0]["reason"],
                "unknown"
            );
        }
    }

    // Second-shrink 403 branch: attempt 0 shrinks role (Admin -> View) triggering retry;
    // attempt 1 shrinks visible_devices (retiring a device while Reader remains active) -> 403!
    for (label, path) in [
        (
            "C1-second-shrink",
            "/api/v1/locations/placements?place=1/2".to_owned(),
        ),
        (
            "C2-buckets-second-shrink",
            format!(
                "/api/v1/locations/telemetry?place=1/2&capabilities=0x0402/0x0000&from={}&to={}&buckets=4",
                t_past - 3_600_000,
                t_past
            ),
        ),
        (
            "C2-points-second-shrink",
            format!("/api/v1/locations/telemetry?place=1/2&capabilities=0x0402/0x0000&at={t_past}"),
        ),
    ] {
        let (app2, core2, svc2) = build_p21_fixture();
        {
            let mut st_lock = svc2.0.lock().unwrap();
            st_lock.canned_placements = Some(Ok(PlacementsResult {
                known_since: 1_000,
                from: 1_000,
                to: t_past,
                spans: vec![],
                place: None,
                truncated: false,
            }));
            st_lock.reader_canned_placements = st_lock.canned_placements.clone();
            st_lock.canned_buckets = Some(Ok(PlaceBucketsResult {
                place: "1/2".into(),
                from: t_past - 3_600_000,
                to: t_past,
                bucket_ms: 900_000.0,
                devices: vec![],
                next_after_device: None,
            }));
            st_lock.reader_canned_buckets = st_lock.canned_buckets.clone();
            st_lock.canned_points = Some(Ok(PlacePointsResult {
                place: "1/2".into(),
                max_age_ms: 900_000,
                moments: vec![],
                next_after_device: None,
            }));
            st_lock.reader_canned_points = st_lock.canned_points.clone();
        }
        let s0 = Arc::new(Notify::new());
        let e0 = Arc::new(Notify::new());
        let s1 = Arc::new(Notify::new());
        let e1 = Arc::new(Notify::new());
        {
            let mut st_lock = svc2.0.lock().unwrap();
            st_lock.stalls.push_back((s0.clone(), e0.clone()));
            st_lock.stalls.push_back((s1.clone(), e1.clone()));
        }
        let app_clone = app2.clone();
        let req_task = tokio::spawn(async move {
            json_call(&app_clone, "GET", &path, Some("admin-user"), None).await
        });
        // Attempt 0 shrinks Admin -> View (triggers retry).
        e0.notified().await;
        {
            let mut c = core2.lock().unwrap();
            let ids: Vec<_> = c.grants().of(&Principal::User(1)).map(|g| g.id).collect();
            for gid in ids {
                c.grants_mut().revoke(gid);
            }
            c.grants_mut()
                .grant(Principal::User(1), Scope::All, Privilege::View, None);
        }
        s0.notify_one();
        // Attempt 1 shrinks visible_devices by retiring device 2 while Reader remains active -> 403!
        e1.notified().await;
        core2.lock().unwrap().retire(DeviceId(2)).unwrap();
        s1.notify_one();
        let (st, _, err) = req_task.await.unwrap();
        assert_eq!(st, StatusCode::FORBIDDEN, "second shrink {label}: {err}");
        assert_eq!(err["code"], "forbidden", "second shrink {label}");
    }
}

#[tokio::test]
async fn astra_repro_legacy_audit_buckets_zero_and_c3_missing_stats() {
    let (app, _core, svc) = build_p21_fixture();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let t_past = now_ms - 60_000;

    // Astra #7: Legacy audit unknown-key and duplicate-key error texts match base parse_audit_limit.
    for q in ["foo=1", "limit=10&limit=20"] {
        let (st, _, err) = json_call(
            &app,
            "GET",
            &format!("/api/v1/locations/audit?{q}"),
            Some("admin-user"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{q}");
        assert_eq!(
            err["error"], "only the `limit` query parameter is accepted",
            "{q}"
        );
    }

    // Astra #7: C2 bucket mode accepts buckets=0 and clamps to 1 (matching device telemetry).
    svc.0.lock().unwrap().canned_buckets = Some(Ok(PlaceBucketsResult {
        place: "1".into(),
        from: t_past - 3_600_000,
        to: t_past,
        bucket_ms: 3_600_000.0,
        devices: vec![],
        next_after_device: None,
    }));
    let (st, _, body) = json_call(
        &app,
        "GET",
        &format!(
            "/api/v1/locations/telemetry?place=1&capabilities=0x0402/0x0000&from={}&to={}&buckets=0",
            t_past - 3_600_000,
            t_past
        ),
        Some("admin-user"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "buckets=0 should clamp to 1: {body}");
    assert_eq!(
        svc.0
            .lock()
            .unwrap()
            .last_buckets_query
            .as_ref()
            .unwrap()
            .buckets,
        1
    );

    // Astra #12: C3 returns 503 unavailable when store omits stats for a requested reported series
    // instead of silently fabricating 0 samples!
    svc.0.lock().unwrap().canned_measurements = Some(Ok(vec![]));
    let (st, _, err) = json_call(
        &app,
        "GET",
        "/api/v1/devices/1/measurements?from=500&to=5000",
        Some("admin-user"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(err["code"], "unavailable");
}
