//! PostgreSQL persistence for sites, rooms, device placements, placement history,
//! location-scoped telemetry, device measurements, and location audit.

use std::collections::{BTreeMap, BTreeSet};

use penatia_core::locations::{
    Catalog, LocationChange, LocationDelta, LocationError, LocationName, MAX_PLACE_MANY,
    MAX_SAFE_INT, PlaceEntry, Placement, PlanOutcome, Room, RoomId, Site, SiteId, plan_change,
    plan_place_many,
};
use penatia_core::model::{CapabilityId, DeviceId, Principal, SeriesId, UnixMillis};
use serde::{Deserialize, Serialize};
use tokio_postgres::IsolationLevel;

use crate::{Pairing, Store, StoreError, corrupt, principal_text};

/// Maximum number of spans returned by C1 (`GET /api/v1/locations/placements`).
pub const MAX_PLACEMENT_SPANS: usize = 1_000;
/// Maximum number of devices returned per page by C2 (`GET /api/v1/locations/telemetry`).
pub const MAX_TELEMETRY_DEVICES: usize = 64;
/// Fast-pass lookback window for point-mode probes and C3 `last_at` lookups (48 hours).
/// Bounds runtime partition pruning to at most 3 daily partitions + default for live devices.
const FAST_LOOKBACK_MS: i64 = 48 * 60 * 60 * 1000;
/// First backward fallback chunk for point-mode probes that miss the 48 h fast pass (14 days).
const FALLBACK_CHUNK_MS: i64 = 14 * 24 * 60 * 60 * 1000;
/// Candidate batch size when scanning devices for paginated C2 queries (`MAX_TELEMETRY_DEVICES = 64`).
const DEVICE_CANDIDATE_BATCH_SIZE: i64 = 128;

#[doc(hidden)]
pub const SQL_PLACE_BUCKETS_CAP: &str = "\
WITH intervals AS (
    SELECT d AS device_id,
           m AS metric_id,
           vf AS from_ts,
           vt AS to_ts
    FROM unnest($1::int8[], $2::int8[], $3::timestamptz[], $4::timestamptz[])
         AS iv(d, m, vf, vt)
)
SELECT t.device_id,
       t.metric_id,
       LEAST(
           GREATEST(
               round((extract(epoch FROM (date_bin($5::bigint * interval '1 microsecond', t.ts, $6::timestamptz) - $6::timestamptz)) * 1000000.0) / $5::float8)::int4,
               0
           ),
           $7::int4 - 1
       ) AS bucket_idx,
       avg(t.value) AS avg_val,
       min(t.value) AS min_val,
       max(t.value) AS max_val,
       count(*) AS n,
       round((max(ARRAY[t.value, extract(epoch FROM t.ts)::float8]))[2] * 1000.0)::bigint AS peak_at,
       (extract(epoch FROM max(t.ts)) * 1000)::bigint AS last_ts_ms
FROM intervals iv
JOIN telemetry.telemetry t
  ON t.device_id = iv.device_id
 AND t.metric_id = iv.metric_id
 AND t.ts >= $8
 AND t.ts <  $9
 AND t.ts >= iv.from_ts
 AND t.ts <  iv.to_ts
WHERE t.metric_id = ANY($10::int8[])
GROUP BY t.device_id, t.metric_id, date_bin($5::bigint * interval '1 microsecond', t.ts, $6::timestamptz)";

const SQL_PLACE_BUCKETS_CAP_GENERIC: &str = "\
WITH intervals AS (
    SELECT d AS device_id,
           m AS metric_id,
           vf AS from_ts,
           vt AS to_ts
    FROM unnest($1::int8[], $2::int8[], $3::timestamptz[], $4::timestamptz[])
         AS iv(d, m, vf, vt)
)
SELECT t.device_id,
       t.metric_id,
       LEAST(
           GREATEST(
               ((((extract(epoch FROM t.ts) * 1000)::bigint - $5::bigint) * $7::bigint)
                / ($6::bigint - $5::bigint))::int4,
               0
           ),
           $8::int4 - 1
       ) AS bucket_idx,
       avg(t.value) AS avg_val,
       min(t.value) AS min_val,
       max(t.value) AS max_val,
       count(*) AS n,
       round((max(ARRAY[t.value, extract(epoch FROM t.ts)::float8]))[2] * 1000.0)::bigint AS peak_at,
       (extract(epoch FROM max(t.ts)) * 1000)::bigint AS last_ts_ms
FROM intervals iv
JOIN telemetry.telemetry t
  ON t.device_id = iv.device_id
 AND t.metric_id = iv.metric_id
 AND t.ts >= $9
 AND t.ts <  $10
 AND t.ts >= iv.from_ts
 AND t.ts <  iv.to_ts
WHERE t.metric_id = ANY($11::int8[])
GROUP BY 1, 2, 3";

#[doc(hidden)]
pub const SQL_PLACE_BUCKETS_RATIO: &str = "\
WITH intervals AS (
    SELECT d AS device_id,
           nm AS num_metric_id,
           dm AS den_metric_id,
           vf AS from_ts,
           vt AS to_ts
    FROM unnest($1::int8[], $2::int8[], $3::int8[], $4::timestamptz[], $5::timestamptz[])
         AS iv(d, nm, dm, vf, vt)
)
SELECT tn.device_id,
       tn.metric_id AS num_metric_id,
       td.metric_id AS den_metric_id,
       LEAST(
           GREATEST(
               round((extract(epoch FROM (date_bin($6::bigint * interval '1 microsecond', tn.ts, $7::timestamptz) - $7::timestamptz)) * 1000000.0) / $6::float8)::int4,
               0
           ),
           $8::int4 - 1
       ) AS bucket_idx,
       avg(tn.value / td.value) AS avg_val,
       min(tn.value / td.value) AS min_val,
       max(tn.value / td.value) AS max_val,
       count(*) AS n,
       round((max(ARRAY[tn.value / td.value, extract(epoch FROM tn.ts)::float8]))[2] * 1000.0)::bigint AS peak_at,
       (extract(epoch FROM max(tn.ts)) * 1000)::bigint AS last_ts_ms
FROM telemetry.telemetry tn
JOIN telemetry.telemetry td
  ON td.device_id = tn.device_id
 AND td.ts = tn.ts
 AND td.value > 0
 AND td.ts >= $9
 AND td.ts <  $10
 AND td.metric_id = ANY($12::int8[])
JOIN intervals iv
  ON iv.device_id = tn.device_id
 AND iv.num_metric_id = tn.metric_id
 AND iv.den_metric_id = td.metric_id
 AND tn.ts >= iv.from_ts
 AND tn.ts <  iv.to_ts
WHERE tn.ts >= $9
  AND tn.ts <  $10
  AND tn.metric_id = ANY($11::int8[])
GROUP BY tn.device_id, tn.metric_id, td.metric_id, date_bin($6::bigint * interval '1 microsecond', tn.ts, $7::timestamptz)";

const SQL_PLACE_BUCKETS_RATIO_GENERIC: &str = "\
WITH intervals AS (
    SELECT d AS device_id,
           nm AS num_metric_id,
           dm AS den_metric_id,
           vf AS from_ts,
           vt AS to_ts
    FROM unnest($1::int8[], $2::int8[], $3::int8[], $4::timestamptz[], $5::timestamptz[])
         AS iv(d, nm, dm, vf, vt)
)
SELECT tn.device_id,
       tn.metric_id AS num_metric_id,
       td.metric_id AS den_metric_id,
       LEAST(
           GREATEST(
               ((((extract(epoch FROM tn.ts) * 1000)::bigint - $6::bigint) * $8::bigint)
                / ($7::bigint - $6::bigint))::int4,
               0
           ),
           $9::int4 - 1
       ) AS bucket_idx,
       avg(tn.value / td.value) AS avg_val,
       min(tn.value / td.value) AS min_val,
       max(tn.value / td.value) AS max_val,
       count(*) AS n,
       round((max(ARRAY[tn.value / td.value, extract(epoch FROM tn.ts)::float8]))[2] * 1000.0)::bigint AS peak_at,
       (extract(epoch FROM max(tn.ts)) * 1000)::bigint AS last_ts_ms
FROM telemetry.telemetry tn
JOIN telemetry.telemetry td
  ON td.device_id = tn.device_id
 AND td.ts = tn.ts
 AND td.value > 0
 AND td.ts >= $10
 AND td.ts <  $11
 AND td.metric_id = ANY($13::int8[])
JOIN intervals iv
  ON iv.device_id = tn.device_id
 AND iv.num_metric_id = tn.metric_id
 AND iv.den_metric_id = td.metric_id
 AND tn.ts >= iv.from_ts
 AND tn.ts <  iv.to_ts
WHERE tn.ts >= $10
  AND tn.ts <  $11
  AND tn.metric_id = ANY($12::int8[])
GROUP BY 1, 2, 3, 4";

#[doc(hidden)]
pub const SQL_PLACE_POINTS_CAP_FAST: &str = "\
SELECT q.idx,
       s.value,
       (extract(epoch FROM s.ts) * 1000)::bigint AS sample_at
FROM unnest($1::int4[], $2::int8[], $3::int8[], $4::timestamptz[], $5::timestamptz[])
     AS q(idx, device_id, metric_id, from_ts, at_ts)
JOIN LATERAL (
    SELECT t.value, t.ts
    FROM telemetry.telemetry t
    WHERE t.device_id = q.device_id
      AND t.metric_id = q.metric_id
      AND t.ts >= $6
      AND t.ts <= $7
      AND t.ts >= q.from_ts
      AND t.ts <= q.at_ts
    ORDER BY t.ts DESC
    LIMIT 1
) s ON true";

#[doc(hidden)]
pub const SQL_PLACE_POINTS_CAP_FALLBACK: &str = "\
SELECT q.idx,
       s.value,
       (extract(epoch FROM s.ts) * 1000)::bigint AS sample_at
FROM unnest($1::int4[], $2::int8[], $3::int8[], $4::timestamptz[], $5::timestamptz[])
     AS q(idx, device_id, metric_id, lo_ts, hi_ts)
JOIN LATERAL (
    SELECT t.value, t.ts
    FROM telemetry.telemetry t
    WHERE t.device_id = q.device_id
      AND t.metric_id = q.metric_id
      AND t.ts >= $6
      AND t.ts <  $7
      AND t.ts >= q.lo_ts
      AND t.ts <  q.hi_ts
    ORDER BY t.ts DESC
    LIMIT 1
) s ON true";

#[doc(hidden)]
pub const SQL_PLACE_POINTS_RATIO_FAST: &str = "\
SELECT q.idx,
       CASE WHEN d.value IS NOT NULL THEN (n.value / d.value) ELSE NULL END AS ratio_val,
       (extract(epoch FROM n.ts) * 1000)::bigint AS num_ts
FROM unnest($1::int4[], $2::int8[], $3::int8[], $4::int8[], $5::timestamptz[], $6::timestamptz[])
     AS q(idx, device_id, num_metric_id, den_metric_id, from_ts, at_ts)
JOIN LATERAL (
    SELECT tn.value, tn.ts
    FROM telemetry.telemetry tn
    WHERE tn.device_id = q.device_id
      AND tn.metric_id = q.num_metric_id
      AND tn.ts >= $7
      AND tn.ts <= $8
      AND tn.ts >= q.from_ts
      AND tn.ts <= q.at_ts
    ORDER BY tn.ts DESC
    LIMIT 1
) n ON true
LEFT JOIN LATERAL (
    SELECT td.value
    FROM telemetry.telemetry td
    WHERE td.device_id = q.device_id
      AND td.metric_id = q.den_metric_id
      AND td.ts = n.ts
      AND td.ts >= $7
      AND td.ts <= $8
      AND td.value > 0
    LIMIT 1
) d ON true";

#[doc(hidden)]
pub const SQL_PLACE_POINTS_RATIO_FALLBACK_ALIGNED: &str = "\
SELECT q.idx,
       CASE WHEN d.value IS NOT NULL THEN (n.value / d.value) ELSE NULL END AS ratio_val,
       (extract(epoch FROM n.ts) * 1000)::bigint AS num_ts
FROM unnest($1::int4[], $2::int8[], $3::int8[], $4::int8[], $5::timestamptz[], $6::timestamptz[])
     AS q(idx, device_id, num_metric_id, den_metric_id, lo_ts, hi_ts)
JOIN LATERAL (
    SELECT tn.value, tn.ts
    FROM telemetry.telemetry tn
    WHERE tn.device_id = q.device_id
      AND tn.metric_id = q.num_metric_id
      AND tn.ts >= $7
      AND tn.ts <  $8
      AND tn.ts >= q.lo_ts
      AND tn.ts <  q.hi_ts
    ORDER BY tn.ts DESC
    LIMIT 1
) n ON true
LEFT JOIN LATERAL (
    SELECT td.value
    FROM telemetry.telemetry td
    WHERE td.device_id = q.device_id
      AND td.metric_id = q.den_metric_id
      AND td.ts = n.ts
      AND td.ts >= $7
      AND td.ts <  $8
      AND td.value > 0
    LIMIT 1
) d ON true";

#[doc(hidden)]
pub const SQL_PLACE_POINTS_RATIO_FALLBACK_JOIN: &str = "\
SELECT q.idx,
       s.ratio_val,
       (extract(epoch FROM s.ts) * 1000)::bigint AS sample_at
FROM unnest($1::int4[], $2::int8[], $3::int8[], $4::int8[], $5::timestamptz[], $6::timestamptz[])
     AS q(idx, device_id, num_metric_id, den_metric_id, lo_ts, hi_ts)
JOIN LATERAL (
    SELECT (tn.value / td.value) AS ratio_val, tn.ts
    FROM telemetry.telemetry tn
    JOIN telemetry.telemetry td
      ON td.device_id = q.device_id
     AND td.metric_id = q.den_metric_id
     AND td.ts = tn.ts
     AND td.ts >= $7
     AND td.ts <  $8
     AND td.ts >= q.lo_ts
     AND td.ts <  q.hi_ts
     AND td.value > 0
    WHERE tn.device_id = q.device_id
      AND tn.metric_id = q.num_metric_id
      AND tn.ts >= $7
      AND tn.ts <  $8
      AND tn.ts >= q.lo_ts
      AND tn.ts <  q.hi_ts
    ORDER BY tn.ts DESC
    LIMIT 1
) s ON true";

fn ms_to_system_time(ms: UnixMillis) -> std::time::SystemTime {
    let dur = std::time::Duration::from_millis(ms.unsigned_abs());
    if ms >= 0 {
        std::time::UNIX_EPOCH + dur
    } else {
        std::time::UNIX_EPOCH - dur
    }
}

/// Clock source used for placement timestamps and audit rows on placement paths.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlacementClock {
    /// Production: PostgreSQL `date_trunc('milliseconds', clock_timestamp())` sampled
    /// after transaction locks are held.
    #[default]
    System,
    /// Pinned tests: fixed Unix millisecond instant.
    Fixed(UnixMillis),
}

/// Consistent point-in-time snapshot loaded inside a repeatable-read transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocationSnapshot {
    pub revision: i64,
    pub catalog: Catalog,
}

/// Outcome of `Store::apply_location_change`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocationMutation {
    pub revision: i64,
    pub changed: bool,
    pub id: i64,
}

/// One moved device in a `place_many` response (with its prior placement for Undo).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MovedDevice {
    pub device_id: DeviceId,
    pub from: Placement,
}

/// Outcome of `Store::place_many`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaceManyMutation {
    pub revision: i64,
    pub changed: bool,
    pub id: i64,
    pub moved: Vec<MovedDevice>,
    pub unchanged: Vec<DeviceId>,
    pub effective_at: Option<UnixMillis>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocationAuditTarget {
    pub kind: String,
    pub id: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocationAuditRef {
    pub id: i64,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocationAuditSnapshot {
    pub site: Option<LocationAuditRef>,
    pub room: Option<LocationAuditRef>,
}

/// One row from `app.location_audit`, matching the HTTP wire schema.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocationAuditEvent {
    pub seq: i64,
    pub at: UnixMillis,
    pub principal: String,
    pub outcome: String,
    pub op: String,
    pub revision: Option<i64>,
    pub target: Option<LocationAuditTarget>,
    pub before: Option<LocationAuditSnapshot>,
    pub after: Option<LocationAuditSnapshot>,
    pub reason: Option<String>,
}

/// Place address used by C1, C2 and C5.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PlaceFilter {
    /// `<site_id>`: the site including all of its rooms and site-only devices.
    Site(SiteId),
    /// `<site_id>/<room_id>`: one room inside the site.
    Room(SiteId, RoomId),
    /// `<site_id>/direct`: devices assigned to the site with no room.
    Direct(SiteId),
    /// `unassigned`: devices with no site.
    Unassigned,
}

impl PlaceFilter {
    #[must_use]
    pub fn canonical_string(self) -> String {
        match self {
            Self::Site(s) => format!("{}", s.0),
            Self::Room(s, r) => format!("{}/{}", s.0, r.0),
            Self::Direct(s) => format!("{}/direct", s.0),
            Self::Unassigned => "unassigned".to_owned(),
        }
    }
}

/// Caller scope for C1 and C2 queries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlacementCaller {
    /// Global admin: sees all places, revisions, and retired devices from durable records.
    /// `visible_active_devices` is `Some(...)` from HTTP (`Core::visible_devices`) or `None`
    /// in direct store tests (meaning all active devices in DB).
    Admin {
        visible_active_devices: Option<BTreeSet<DeviceId>>,
    },
    /// Non-admin reader: restricted to its own `reader_view` projection, no revisions,
    /// no retired devices, hidden places redacted to `unknown`.
    Reader {
        visible_active_devices: BTreeSet<DeviceId>,
    },
}

/// Query for C1 (`GET /api/v1/locations/placements`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlacementsTarget {
    Device(DeviceId),
    Place(PlaceFilter),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacementsQuery {
    pub target: PlacementsTarget,
    pub from: Option<UnixMillis>,
    pub to: Option<UnixMillis>,
    pub now: UnixMillis,
    pub caller: PlacementCaller,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlacementSpanKind {
    Placed,
    Unassigned,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacementSpan {
    pub device_id: DeviceId,
    pub retired: bool,
    pub kind: PlacementSpanKind,
    pub site_id: Option<SiteId>,
    pub room_id: Option<RoomId>,
    pub from: UnixMillis,
    pub to: Option<UnixMillis>,
    pub since_at_least: bool,
    /// `None` = omitted from JSON (Reader, or non-placed span); `Some(None)` = `null`; `Some(Some(r))` = revision.
    pub from_revision: Option<Option<i64>>,
    pub to_revision: Option<Option<i64>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaceOccupancy {
    pub ever_occupied: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacementsResult {
    pub known_since: UnixMillis,
    pub from: UnixMillis,
    pub to: UnixMillis,
    pub spans: Vec<PlacementSpan>,
    pub place: Option<PlaceOccupancy>,
    pub truncated: bool,
}

/// One requested ratio `<numerator>:<denominator>` for C2.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RatioSpec {
    pub numerator: CapabilityId,
    pub denominator: CapabilityId,
}

impl RatioSpec {
    #[must_use]
    pub fn label(&self) -> String {
        format!("{}:{}", self.numerator, self.denominator)
    }
}

/// Query for C2 bucket mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaceBucketsQuery {
    pub place: PlaceFilter,
    pub capabilities: Vec<CapabilityId>,
    pub ratios: Vec<RatioSpec>,
    pub from: UnixMillis,
    pub to: UnixMillis,
    pub buckets: u32,
    pub after_device: Option<DeviceId>,
    pub caller: PlacementCaller,
    /// Optional per-active-device set of `(endpoint, canonical_capability_id)` the caller may read.
    /// `None` (direct store tests) permits every `readable = true` capability in `app.capabilities`.
    pub allowed_active_caps: Option<BTreeMap<DeviceId, BTreeSet<(u16, String)>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VisitBounds {
    pub from: UnixMillis,
    pub to: Option<UnixMillis>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnknownBounds {
    pub from: UnixMillis,
    pub to: UnixMillis,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TelemetrySeriesKind {
    Capability,
    Ratio,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlaceBucketPoint {
    pub index: u32,
    pub avg: f64,
    pub min: f64,
    pub max: f64,
    pub n: i64,
    pub peak_at: UnixMillis,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlaceTelemetrySeries {
    pub kind: TelemetrySeriesKind,
    pub endpoint: u16,
    pub capability: String,
    pub unit: Option<String>,
    pub samples: i64,
    pub last_at: Option<UnixMillis>,
    pub points: Vec<PlaceBucketPoint>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlaceBucketDevice {
    pub device: DeviceId,
    pub current: bool,
    pub retired: bool,
    pub visits: Vec<VisitBounds>,
    pub unknown: Vec<UnknownBounds>,
    pub series: Vec<PlaceTelemetrySeries>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlaceBucketsResult {
    pub place: String,
    pub from: UnixMillis,
    pub to: UnixMillis,
    pub bucket_ms: f64,
    pub devices: Vec<PlaceBucketDevice>,
    pub next_after_device: Option<DeviceId>,
}

/// Query for C2 point mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacePointsQuery {
    pub place: PlaceFilter,
    pub capabilities: Vec<CapabilityId>,
    pub ratios: Vec<RatioSpec>,
    pub at: Vec<UnixMillis>,
    pub max_age_ms: i64,
    pub after_device: Option<DeviceId>,
    pub caller: PlacementCaller,
    pub allowed_active_caps: Option<BTreeMap<DeviceId, BTreeSet<(u16, String)>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PointReadingReason {
    Ok,
    Outside,
    Missing,
    Unknown,
    Unsupported,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PointReading {
    pub kind: TelemetrySeriesKind,
    pub endpoint: Option<u16>,
    pub capability: String,
    pub unit: Option<String>,
    pub value: Option<f64>,
    pub sample_at: Option<UnixMillis>,
    pub age_ms: Option<i64>,
    pub fresh: bool,
    pub reason: PointReadingReason,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PointMomentDevice {
    pub device: DeviceId,
    pub retired: bool,
    pub inside: Option<bool>,
    pub visit: Option<VisitBounds>,
    pub readings: Vec<PointReading>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PointMoment {
    pub at: UnixMillis,
    pub devices: Vec<PointMomentDevice>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlacePointsResult {
    pub place: String,
    pub max_age_ms: i64,
    pub moments: Vec<PointMoment>,
    pub next_after_device: Option<DeviceId>,
}

/// Per-series reported telemetry stats for C3 (`GET /api/v1/devices/{id}/measurements`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MeasurementStats {
    pub series: SeriesId,
    pub first_at: Option<UnixMillis>,
    pub last_at: Option<UnixMillis>,
    pub samples: i64,
}

/// Query for C5 (`GET /api/v1/locations/audit`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocationAuditQuery {
    pub limit: u32,
    pub place: Option<PlaceFilter>,
    pub before: Option<i64>,
    pub after: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocationAuditPage {
    pub events: Vec<LocationAuditEvent>,
    pub next_before: Option<i64>,
}

/// Which protected route produced an authenticated 403 denial record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocationDenialOp {
    ChangeLocations,
    ReadAudit,
}

impl LocationDenialOp {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ChangeLocations => "change_locations",
            Self::ReadAudit => "read_audit",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LocationStoreError {
    #[error("locations changed; refresh and try again")]
    StaleRevision,
    #[error("{0}")]
    NotFound(&'static str),
    #[error("{0}")]
    DuplicateName(&'static str),
    #[error("{0}")]
    Limit(&'static str),
    #[error("cannot delete while still in use")]
    NotEmpty {
        device_count: usize,
        room_count: usize,
    },
    #[error("device registration is still pending")]
    RegistrationPending,
    #[error("name must be 1–64 valid characters after trimming spaces")]
    InvalidName,
    #[error("room does not belong to the specified site")]
    RoomNotInSite,
    #[error("{0}")]
    InvalidBatch(&'static str),
    #[error("{0}")]
    InvalidQuery(&'static str),
    #[error("locations storage is unavailable")]
    Unavailable(#[source] StoreError),
}

impl From<LocationError> for LocationStoreError {
    fn from(err: LocationError) -> Self {
        match err {
            LocationError::InvalidName => Self::InvalidName,
            LocationError::NotFound(msg) => Self::NotFound(msg),
            LocationError::DuplicateName(msg) => Self::DuplicateName(msg),
            LocationError::Limit(msg) => Self::Limit(msg),
            LocationError::NotEmpty {
                device_count,
                room_count,
            } => Self::NotEmpty {
                device_count,
                room_count,
            },
            LocationError::RoomNotInSite => Self::RoomNotInSite,
            LocationError::InvalidBatch(msg) => Self::InvalidBatch(msg),
        }
    }
}

impl From<StoreError> for LocationStoreError {
    fn from(err: StoreError) -> Self {
        Self::Unavailable(err)
    }
}

impl From<tokio_postgres::Error> for LocationStoreError {
    fn from(err: tokio_postgres::Error) -> Self {
        Self::Unavailable(StoreError::from(err))
    }
}

impl From<deadpool_postgres::PoolError> for LocationStoreError {
    fn from(err: deadpool_postgres::PoolError) -> Self {
        Self::Unavailable(StoreError::from(err))
    }
}

fn site_snapshot(id: SiteId, name: &LocationName) -> LocationAuditSnapshot {
    LocationAuditSnapshot {
        site: Some(LocationAuditRef {
            id: id.0,
            name: name.as_str().to_owned(),
        }),
        room: None,
    }
}

fn room_snapshot(
    site_id: SiteId,
    site_name: &LocationName,
    room_id: RoomId,
    room_name: &LocationName,
) -> LocationAuditSnapshot {
    LocationAuditSnapshot {
        site: Some(LocationAuditRef {
            id: site_id.0,
            name: site_name.as_str().to_owned(),
        }),
        room: Some(LocationAuditRef {
            id: room_id.0,
            name: room_name.as_str().to_owned(),
        }),
    }
}

fn placement_snapshot(
    catalog: &Catalog,
    placement: Placement,
) -> Result<LocationAuditSnapshot, StoreError> {
    match placement {
        Placement::Unassigned => Ok(LocationAuditSnapshot {
            site: None,
            room: None,
        }),
        Placement::Site(sid) => {
            let site = catalog
                .sites
                .get(&sid)
                .ok_or_else(|| corrupt(format!("missing site {}", sid.0)))?;
            Ok(site_snapshot(sid, &site.name))
        }
        Placement::Room(sid, rid) => {
            let site = catalog
                .sites
                .get(&sid)
                .ok_or_else(|| corrupt(format!("missing site {}", sid.0)))?;
            let room = catalog
                .rooms
                .get(&rid)
                .ok_or_else(|| corrupt(format!("missing room {}", rid.0)))?;
            Ok(room_snapshot(sid, &site.name, rid, &room.name))
        }
    }
}

async fn load_catalog_tx(tx: &tokio_postgres::Transaction<'_>) -> Result<Catalog, StoreError> {
    let mut sites = BTreeMap::new();
    for row in tx
        .query("SELECT id, name FROM app.sites ORDER BY id", &[])
        .await?
    {
        let id = SiteId(row.get(0));
        let name = LocationName::from_canonical(row.get(1)).map_err(corrupt)?;
        sites.insert(id, Site { id, name });
    }
    let mut rooms = BTreeMap::new();
    for row in tx
        .query("SELECT id, site_id, name FROM app.rooms ORDER BY id", &[])
        .await?
    {
        let id = RoomId(row.get(0));
        let site_id = SiteId(row.get(1));
        let name = LocationName::from_canonical(row.get(2)).map_err(corrupt)?;
        rooms.insert(id, Room { id, site_id, name });
    }
    let mut placements = BTreeMap::new();
    for row in tx
        .query(
            "SELECT id, site_id, room_id FROM app.devices WHERE lifecycle <> 'removed' ORDER BY id",
            &[],
        )
        .await?
    {
        let device_id = DeviceId(row.get(0));
        let site_id = row.get::<_, Option<i64>>(1).map(SiteId);
        let room_id = row.get::<_, Option<i64>>(2).map(RoomId);
        let placement = Placement::from_columns(site_id, room_id).map_err(corrupt)?;
        placements.insert(device_id, placement);
    }
    Ok(Catalog {
        sites,
        rooms,
        placements,
    })
}

struct SuccessAuditRow<'a> {
    at: Option<UnixMillis>,
    principal: &'a Principal,
    op: &'a str,
    revision: i64,
    target_kind: &'a str,
    target_id: i64,
    before: Option<&'a LocationAuditSnapshot>,
    after: Option<&'a LocationAuditSnapshot>,
    reason: Option<&'a str>,
}

async fn insert_success_audit(
    tx: &tokio_postgres::Transaction<'_>,
    row: &SuccessAuditRow<'_>,
) -> Result<(), StoreError> {
    let before_json = row
        .before
        .map(serde_json::to_string)
        .transpose()
        .map_err(corrupt)?;
    let after_json = row
        .after
        .map(serde_json::to_string)
        .transpose()
        .map_err(corrupt)?;
    if let Some(at_ms) = row.at {
        tx.execute(
            "INSERT INTO app.location_audit
                 (at, principal, outcome, op, revision, target_kind, target_id,
                  before_snapshot, after_snapshot, reason)
             VALUES (timestamptz 'epoch' + ($1::bigint * interval '1 millisecond'),
                     $2, 'changed', $3, $4, $5, $6,
                     ($7::text)::jsonb, ($8::text)::jsonb, $9)",
            &[
                &at_ms,
                &principal_text(row.principal),
                &row.op,
                &row.revision,
                &row.target_kind,
                &row.target_id,
                &before_json,
                &after_json,
                &row.reason,
            ],
        )
        .await?;
    } else {
        tx.execute(
            "INSERT INTO app.location_audit
                 (principal, outcome, op, revision, target_kind, target_id,
                  before_snapshot, after_snapshot, reason)
             VALUES ($1, 'changed', $2, $3, $4, $5, ($6::text)::jsonb, ($7::text)::jsonb, $8)",
            &[
                &principal_text(row.principal),
                &row.op,
                &row.revision,
                &row.target_kind,
                &row.target_id,
                &before_json,
                &after_json,
                &row.reason,
            ],
        )
        .await?;
    }
    Ok(())
}

/// Compute one effective millisecond instant for a set of locked devices:
/// max(clock, max(from_at, to_at) + 1 ms across device_placements, max(to_at) across placement_unknown).
async fn compute_effective_instant(
    tx: &tokio_postgres::Transaction<'_>,
    device_ids: &[i64],
    clock: PlacementClock,
) -> Result<UnixMillis, StoreError> {
    let base_ms: i64 = match clock {
        PlacementClock::Fixed(ms) => ms,
        PlacementClock::System => tx
            .query_one(
                "SELECT (extract(epoch FROM date_trunc('milliseconds', clock_timestamp())) * 1000)::bigint",
                &[],
            )
            .await?
            .get(0),
    };
    if device_ids.is_empty() {
        return Ok(base_ms);
    }
    let row = tx
        .query_one(
            "SELECT
                 (SELECT max((extract(epoch FROM date_trunc('milliseconds', GREATEST(from_at, COALESCE(to_at, from_at)))) * 1000)::bigint)
                  FROM app.device_placements
                  WHERE device_id = ANY($1)),
                 (SELECT max((extract(epoch FROM date_trunc('milliseconds', to_at)) * 1000)::bigint)
                  FROM app.placement_unknown
                  WHERE device_id = ANY($1))",
            &[&device_ids],
        )
        .await?;
    let max_placement: Option<i64> = row.get(0);
    let max_unknown: Option<i64> = row.get(1);

    let mut eff = base_ms;
    if let Some(p) = max_placement {
        eff = eff.max(p.saturating_add(1));
    }
    if let Some(u) = max_unknown {
        eff = eff.max(u);
    }
    Ok(eff)
}

async fn write_placement_interval(
    tx: &tokio_postgres::Transaction<'_>,
    device_id: DeviceId,
    after: Placement,
    effective_at: UnixMillis,
    revision: i64,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE app.device_placements
         SET to_at = timestamptz 'epoch' + ($2::bigint * interval '1 millisecond'),
             to_revision = $3
         WHERE device_id = $1 AND to_at IS NULL",
        &[&device_id.0, &effective_at, &revision],
    )
    .await?;
    if let Some(site_id) = after.site_id() {
        let room_id = after.room_id().map(|r| r.0);
        tx.execute(
            "INSERT INTO app.device_placements
                 (device_id, site_id, room_id, from_at, to_at, from_revision, to_revision, provenance)
             VALUES
                 ($1, $2, $3,
                  timestamptz 'epoch' + ($4::bigint * interval '1 millisecond'),
                  NULL, $5, NULL, 'live')",
            &[&device_id.0, &site_id.0, &room_id, &effective_at, &revision],
        )
        .await?;
    }
    Ok(())
}

// ---- Timeline construction shared by C1 and C2 -----------------------------

#[derive(Clone, Debug)]
struct RawPlacementRow {
    site_id: SiteId,
    room_id: Option<RoomId>,
    from_at: UnixMillis,
    to_at: Option<UnixMillis>,
    from_revision: Option<i64>,
    to_revision: Option<i64>,
    provenance: String,
}

#[derive(Clone, Debug)]
struct RawDeviceMeta {
    id: DeviceId,
    created_at: UnixMillis,
    retired: bool,
    current_site_id: Option<SiteId>,
    current_room_id: Option<RoomId>,
    removal: Option<(Option<UnixMillis>, String)>,
}

#[derive(Clone, Debug)]
struct CanonicalSpan {
    kind: PlacementSpanKind,
    site_id: Option<SiteId>,
    room_id: Option<RoomId>,
    from: UnixMillis,
    to: Option<UnixMillis>,
    since_at_least: bool,
    from_revision: Option<i64>,
    to_revision: Option<i64>,
}

#[derive(Clone, Debug)]
struct ReaderProjection {
    sites: BTreeSet<SiteId>,
    rooms: BTreeSet<RoomId>,
}

impl ReaderProjection {
    fn from_catalog(catalog: &Catalog, visible_active: &BTreeSet<DeviceId>) -> Self {
        let view = catalog.reader_view(visible_active);
        Self {
            sites: view.sites.into_iter().map(|s| s.id).collect(),
            rooms: view.rooms.into_iter().map(|r| r.id).collect(),
        }
    }

    fn allows_place(&self, catalog: &Catalog, place: PlaceFilter) -> bool {
        match place {
            PlaceFilter::Site(sid) | PlaceFilter::Direct(sid) => self.sites.contains(&sid),
            PlaceFilter::Room(sid, rid) => {
                self.rooms.contains(&rid)
                    && catalog.rooms.get(&rid).is_some_and(|r| r.site_id == sid)
            }
            PlaceFilter::Unassigned => true,
        }
    }

    fn allows_span(&self, site_id: SiteId, room_id: Option<RoomId>) -> bool {
        match room_id {
            Some(rid) => self.sites.contains(&site_id) && self.rooms.contains(&rid),
            None => self.sites.contains(&site_id),
        }
    }
}

fn validate_place_exists(
    catalog: &Catalog,
    place: PlaceFilter,
    reader: Option<&ReaderProjection>,
) -> Result<(), LocationStoreError> {
    if let Some(proj) = reader {
        if !proj.allows_place(catalog, place) {
            return Err(LocationStoreError::NotFound("place not found"));
        }
        return Ok(());
    }
    match place {
        PlaceFilter::Site(sid) | PlaceFilter::Direct(sid) => {
            if !catalog.sites.contains_key(&sid) {
                return Err(LocationStoreError::NotFound("site not found"));
            }
        }
        PlaceFilter::Room(sid, rid) => {
            if !catalog.sites.contains_key(&sid) {
                return Err(LocationStoreError::NotFound("site not found"));
            }
            match catalog.rooms.get(&rid) {
                Some(room) if room.site_id == sid => {}
                _ => return Err(LocationStoreError::NotFound("room not found")),
            }
        }
        PlaceFilter::Unassigned => {}
    }
    Ok(())
}

/// Merge overlapping or adjacent half-open intervals `[from, to)`.
fn merge_intervals(mut intervals: Vec<(UnixMillis, UnixMillis)>) -> Vec<(UnixMillis, UnixMillis)> {
    intervals.retain(|(a, b)| a < b);
    intervals.sort_by_key(|(a, b)| (*a, *b));
    let mut merged: Vec<(UnixMillis, UnixMillis)> = Vec::new();
    for (from, to) in intervals {
        if let Some(last) = merged.last_mut()
            && from <= last.1
        {
            if to > last.1 {
                last.1 = to;
            }
            continue;
        }
        merged.push((from, to));
    }
    merged
}

/// Build the complete, gap-free canonical timeline over `[life_start, life_end_or_infinity)`
/// for a single device, applying lifetime bounds, `known_since`, persisted unknown gaps,
/// legacy removal tails, and reader visibility redaction.
fn build_device_timeline(
    dev: &RawDeviceMeta,
    placements: &[RawPlacementRow],
    persisted_unknowns: &[(UnixMillis, UnixMillis)],
    known_since: UnixMillis,
    cutover_at: UnixMillis,
    reader: Option<&ReaderProjection>,
) -> Vec<CanonicalSpan> {
    let life_start = dev.created_at;
    let life_end: Option<UnixMillis> = if dev.retired {
        match &dev.removal {
            Some((Some(removed_at), _)) => Some(*removed_at),
            _ => Some(cutover_at.max(life_start)),
        }
    } else {
        None
    };

    if let Some(end) = life_end
        && life_start >= end
    {
        return Vec::new();
    }

    // 1. Collect all bounded unknown intervals, plus track whether an open hidden placement
    //    extends to infinity (for a Reader).
    let mut unknown_raw: Vec<(UnixMillis, UnixMillis)> = Vec::new();
    let mut open_unknown_from: Option<UnixMillis> = None;

    if life_start < known_since {
        let end = life_end.map_or(known_since, |e| e.min(known_since));
        if life_start < end {
            unknown_raw.push((life_start, end));
        }
    }

    for &(u_from, u_to) in persisted_unknowns {
        let f = u_from.max(life_start);
        let t = life_end.map_or(u_to, |e| u_to.min(e));
        if f < t {
            unknown_raw.push((f, t));
        }
    }

    // Legacy removal tail: from last known closing boundary (or max(known_since, created_at)) to cutover_at.
    if dev.retired && dev.removal.as_ref().is_none_or(|(t, _)| t.is_none()) {
        let known_from = known_since.max(life_start);
        let obs_at = cutover_at.max(life_start);
        let last_boundary = placements
            .iter()
            .filter_map(|p| p.to_at)
            .max()
            .unwrap_or(known_from)
            .max(known_from);
        if last_boundary < obs_at {
            unknown_raw.push((last_boundary, obs_at));
        }
    }

    // Visible placements (after reader redaction).
    let mut visible_placed: Vec<CanonicalSpan> = Vec::new();
    for p in placements {
        let f = p.from_at.max(life_start);
        let t = match (p.to_at, life_end) {
            (Some(pt), Some(le)) => Some(pt.min(le)),
            (Some(pt), None) => Some(pt),
            (None, Some(le)) => Some(le),
            (None, None) => None,
        };
        if let Some(te) = t
            && f >= te
        {
            continue;
        }
        if let Some(proj) = reader
            && !proj.allows_span(p.site_id, p.room_id)
        {
            match t {
                Some(te) => unknown_raw.push((f, te)),
                None => {
                    open_unknown_from = Some(match open_unknown_from {
                        Some(cur) => cur.min(f),
                        None => f,
                    });
                }
            }
            continue;
        }
        visible_placed.push(CanonicalSpan {
            kind: PlacementSpanKind::Placed,
            site_id: Some(p.site_id),
            room_id: p.room_id,
            from: f,
            to: t,
            since_at_least: p.provenance == "observed_at_cutover",
            from_revision: p.from_revision,
            to_revision: p.to_revision,
        });
    }

    let mut unknown_merged = merge_intervals(unknown_raw);
    // If there is an open unknown tail (reader hidden current placement), merge any overlapping
    // bounded unknowns into it.
    if let Some(mut open_from) = open_unknown_from {
        unknown_merged.retain(|&(uf, ut)| {
            if ut >= open_from {
                open_from = open_from.min(uf);
                false
            } else {
                true
            }
        });
        open_unknown_from = Some(open_from);
    }

    // 2. Build a unified sorted list of known-placed (subtracting unknown) and unknown pieces.
    let mut pieces: Vec<CanonicalSpan> = Vec::new();
    for (uf, ut) in &unknown_merged {
        pieces.push(CanonicalSpan {
            kind: PlacementSpanKind::Unknown,
            site_id: None,
            room_id: None,
            from: *uf,
            to: Some(*ut),
            since_at_least: false,
            from_revision: None,
            to_revision: None,
        });
    }
    if let Some(of) = open_unknown_from {
        pieces.push(CanonicalSpan {
            kind: PlacementSpanKind::Unknown,
            site_id: None,
            room_id: None,
            from: of,
            to: None,
            since_at_least: false,
            from_revision: None,
            to_revision: None,
        });
    }

    for p in visible_placed {
        let mut seg_start = p.from;
        let seg_end = p.to; // None = +inf
        let mut remaining_end = seg_end;
        if let Some(of) = open_unknown_from {
            remaining_end = Some(remaining_end.map_or(of, |e| e.min(of)));
        }
        for &(uf, ut) in &unknown_merged {
            if ut <= seg_start {
                continue;
            }
            if let Some(re) = remaining_end
                && uf >= re
            {
                break;
            }
            if uf > seg_start {
                pieces.push(CanonicalSpan {
                    kind: PlacementSpanKind::Placed,
                    site_id: p.site_id,
                    room_id: p.room_id,
                    from: seg_start,
                    to: Some(uf),
                    since_at_least: p.since_at_least && seg_start == p.from,
                    from_revision: p.from_revision,
                    to_revision: p.to_revision,
                });
            }
            seg_start = seg_start.max(ut);
        }
        if remaining_end.is_none_or(|re| seg_start < re) {
            pieces.push(CanonicalSpan {
                kind: PlacementSpanKind::Placed,
                site_id: p.site_id,
                room_id: p.room_id,
                from: seg_start,
                to: remaining_end,
                since_at_least: p.since_at_least && seg_start == p.from,
                from_revision: p.from_revision,
                to_revision: p.to_revision,
            });
        }
    }

    pieces.sort_by_key(|s| s.from);

    // 3. Fill any gaps between `life_start` and `life_end` (or infinity) with `unassigned`.
    let mut timeline: Vec<CanonicalSpan> = Vec::new();
    let mut cursor = life_start;
    for piece in pieces {
        if piece.from > cursor {
            timeline.push(CanonicalSpan {
                kind: PlacementSpanKind::Unassigned,
                site_id: None,
                room_id: None,
                from: cursor,
                to: Some(piece.from),
                since_at_least: false,
                from_revision: None,
                to_revision: None,
            });
        }
        if let Some(t) = piece.to {
            cursor = cursor.max(t);
        } else {
            cursor = i64::MAX;
        }
        timeline.push(piece);
    }

    if cursor != i64::MAX {
        match life_end {
            Some(end) if cursor < end => {
                timeline.push(CanonicalSpan {
                    kind: PlacementSpanKind::Unassigned,
                    site_id: None,
                    room_id: None,
                    from: cursor,
                    to: Some(end),
                    since_at_least: false,
                    from_revision: None,
                    to_revision: None,
                });
            }
            None => {
                timeline.push(CanonicalSpan {
                    kind: PlacementSpanKind::Unassigned,
                    site_id: None,
                    room_id: None,
                    from: cursor,
                    to: None,
                    since_at_least: false,
                    from_revision: None,
                    to_revision: None,
                });
            }
            _ => {}
        }
    }

    timeline
}

/// Coalesce consecutive `placed` spans in the same site `sid` (for `PlaceFilter::Site(sid)`).
fn coalesce_site_spans(timeline: &[CanonicalSpan], sid: SiteId) -> Vec<CanonicalSpan> {
    let mut out: Vec<CanonicalSpan> = Vec::new();
    for span in timeline {
        if span.kind == PlacementSpanKind::Placed
            && span.site_id == Some(sid)
            && let Some(last) = out.last_mut()
            && last.kind == PlacementSpanKind::Placed
            && last.site_id == Some(sid)
            && last.to == Some(span.from)
        {
            last.room_id = span.room_id;
            last.to = span.to;
            last.to_revision = span.to_revision;
            continue;
        }
        out.push(span.clone());
    }
    out
}

fn span_matches_place(span: &CanonicalSpan, place: PlaceFilter) -> bool {
    match place {
        PlaceFilter::Site(sid) => {
            span.kind == PlacementSpanKind::Placed && span.site_id == Some(sid)
        }
        PlaceFilter::Room(sid, rid) => {
            span.kind == PlacementSpanKind::Placed
                && span.site_id == Some(sid)
                && span.room_id == Some(rid)
        }
        PlaceFilter::Direct(sid) => {
            span.kind == PlacementSpanKind::Placed
                && span.site_id == Some(sid)
                && span.room_id.is_none()
        }
        PlaceFilter::Unassigned => span.kind == PlacementSpanKind::Unassigned,
    }
}

fn device_is_currently_in_place(
    dev: &RawDeviceMeta,
    place: PlaceFilter,
    reader: Option<&ReaderProjection>,
) -> bool {
    if dev.retired {
        return false;
    }
    if let (Some(proj), Some(sid)) = (reader, dev.current_site_id)
        && !proj.allows_span(sid, dev.current_room_id)
    {
        return false;
    }
    match place {
        PlaceFilter::Site(sid) => dev.current_site_id == Some(sid),
        PlaceFilter::Room(sid, rid) => {
            dev.current_site_id == Some(sid) && dev.current_room_id == Some(rid)
        }
        PlaceFilter::Direct(sid) => {
            dev.current_site_id == Some(sid) && dev.current_room_id.is_none()
        }
        PlaceFilter::Unassigned => dev.current_site_id.is_none(),
    }
}

fn spans_overlap_window(
    from: UnixMillis,
    to: Option<UnixMillis>,
    win_from: UnixMillis,
    win_to: UnixMillis,
) -> bool {
    from < win_to && to.is_none_or(|t| t > win_from)
}

async fn load_history_start_tx(
    tx: &tokio_postgres::Transaction<'_>,
) -> Result<(UnixMillis, UnixMillis), StoreError> {
    let row = tx
        .query_one(
            "SELECT (extract(epoch FROM date_trunc('milliseconds', known_since)) * 1000)::bigint,
                    (extract(epoch FROM date_trunc('milliseconds', cutover_at)) * 1000)::bigint
             FROM app.placement_history_start
             WHERE id = true",
            &[],
        )
        .await?;
    Ok((row.get(0), row.get(1)))
}

#[derive(Clone, Copy)]
enum DeviceLoadScope {
    One(DeviceId),
    ForPlace {
        place: PlaceFilter,
        after_device: Option<DeviceId>,
    },
}

fn filter_device_meta_rows(
    rows: &[tokio_postgres::Row],
    caller: &PlacementCaller,
) -> Vec<RawDeviceMeta> {
    let mut out = Vec::new();
    for row in rows {
        let id = DeviceId(row.get(0));
        let retired = row.get::<_, &str>(2) == "removed";
        let visible = match caller {
            PlacementCaller::Admin {
                visible_active_devices,
            } => {
                if retired {
                    true
                } else {
                    visible_active_devices
                        .as_ref()
                        .is_none_or(|set| set.contains(&id))
                }
            }
            PlacementCaller::Reader {
                visible_active_devices,
            } => !retired && visible_active_devices.contains(&id),
        };
        if !visible {
            continue;
        }
        let removal = row
            .get::<_, Option<String>>(6)
            .map(|prov| (row.get::<_, Option<i64>>(5), prov));
        out.push(RawDeviceMeta {
            id,
            created_at: row.get(1),
            retired,
            current_site_id: row.get::<_, Option<i64>>(3).map(SiteId),
            current_room_id: row.get::<_, Option<i64>>(4).map(RoomId),
            removal,
        });
    }
    out
}

/// Fetch one bounded batch of candidate devices (`d.id > after_id`, `ORDER BY d.id LIMIT limit`)
/// for a place filter. Returns `(visible_devices, last_raw_id, has_more_raw_rows)`.
async fn load_devices_meta_batch_tx(
    tx: &tokio_postgres::Transaction<'_>,
    place: PlaceFilter,
    after_id: i64,
    limit: i64,
    caller: &PlacementCaller,
) -> Result<(Vec<RawDeviceMeta>, Option<i64>, bool), StoreError> {
    let rows = match place {
        PlaceFilter::Site(sid) => {
            tx.query(
                "SELECT d.id,
                        (extract(epoch FROM date_trunc('milliseconds', d.created_at)) * 1000)::bigint,
                        d.lifecycle,
                        d.site_id,
                        d.room_id,
                        (extract(epoch FROM date_trunc('milliseconds', r.removed_at)) * 1000)::bigint,
                        r.provenance
                 FROM app.devices d
                 LEFT JOIN app.device_removals r ON r.device_id = d.id
                 WHERE d.id > $1
                   AND (
                       d.site_id = $2
                       OR EXISTS (
                           SELECT 1 FROM app.device_placements p
                           WHERE p.device_id = d.id AND p.site_id = $2
                       )
                   )
                 ORDER BY d.id
                 LIMIT $3",
                &[&after_id, &sid.0, &limit],
            )
            .await?
        }
        PlaceFilter::Room(sid, rid) => {
            tx.query(
                "SELECT d.id,
                        (extract(epoch FROM date_trunc('milliseconds', d.created_at)) * 1000)::bigint,
                        d.lifecycle,
                        d.site_id,
                        d.room_id,
                        (extract(epoch FROM date_trunc('milliseconds', r.removed_at)) * 1000)::bigint,
                        r.provenance
                 FROM app.devices d
                 LEFT JOIN app.device_removals r ON r.device_id = d.id
                 WHERE d.id > $1
                   AND (
                       (d.site_id = $2 AND d.room_id = $3)
                       OR EXISTS (
                           SELECT 1 FROM app.device_placements p
                           WHERE p.device_id = d.id
                             AND p.site_id = $2
                             AND p.room_id = $3
                       )
                   )
                 ORDER BY d.id
                 LIMIT $4",
                &[&after_id, &sid.0, &rid.0, &limit],
            )
            .await?
        }
        PlaceFilter::Direct(sid) => {
            tx.query(
                "SELECT d.id,
                        (extract(epoch FROM date_trunc('milliseconds', d.created_at)) * 1000)::bigint,
                        d.lifecycle,
                        d.site_id,
                        d.room_id,
                        (extract(epoch FROM date_trunc('milliseconds', r.removed_at)) * 1000)::bigint,
                        r.provenance
                 FROM app.devices d
                 LEFT JOIN app.device_removals r ON r.device_id = d.id
                 WHERE d.id > $1
                   AND (
                       (d.site_id = $2 AND d.room_id IS NULL)
                       OR EXISTS (
                           SELECT 1 FROM app.device_placements p
                           WHERE p.device_id = d.id
                             AND p.site_id = $2
                             AND p.room_id IS NULL
                       )
                   )
                 ORDER BY d.id
                 LIMIT $3",
                &[&after_id, &sid.0, &limit],
            )
            .await?
        }
        PlaceFilter::Unassigned => {
            tx.query(
                "SELECT d.id,
                        (extract(epoch FROM date_trunc('milliseconds', d.created_at)) * 1000)::bigint,
                        d.lifecycle,
                        d.site_id,
                        d.room_id,
                        (extract(epoch FROM date_trunc('milliseconds', r.removed_at)) * 1000)::bigint,
                        r.provenance
                 FROM app.devices d
                 LEFT JOIN app.device_removals r ON r.device_id = d.id
                 WHERE d.id > $1
                 ORDER BY d.id
                 LIMIT $2",
                &[&after_id, &limit],
            )
            .await?
        }
    };
    let last_raw_id = rows.last().map(|r| r.get::<_, i64>(0));
    let has_more = i64::try_from(rows.len()).unwrap_or(i64::MAX) >= limit;
    let visible = filter_device_meta_rows(&rows, caller);
    Ok((visible, last_raw_id, has_more))
}

#[derive(Clone, Copy)]
struct PendingProbe {
    idx: i32,
    visit_from: i64,
    search_hi: i64,
}

struct PendingGroup {
    probes: Vec<PendingProbe>,
    chunk_ms: i64,
}

/// Shared chunk-doubling backward fallback resolver for point-mode probes (capabilities
/// and ratios). Groups unresolved probes by series key, searches backward in bounded
/// chunks (`chunk_ms`, doubling on miss and resetting to `FALLBACK_CHUNK_MS` after a
/// partial hit), and distributes each found reading to every covered moment.
async fn resolve_pending_probes<K, F, Fut>(
    pending_by_key: &mut BTreeMap<K, PendingGroup>,
    answers: &mut BTreeMap<i32, (f64, UnixMillis)>,
    mut fetch: F,
) -> Result<(), StoreError>
where
    K: Ord + Copy,
    F: FnMut(&[K], &[i64], &[i64]) -> Fut,
    Fut: std::future::Future<Output = Result<BTreeMap<usize, (f64, UnixMillis)>, StoreError>>,
{
    while !pending_by_key.is_empty() {
        let keys: Vec<K> = pending_by_key.keys().copied().collect();
        let mut g_lo: Vec<i64> = Vec::with_capacity(keys.len());
        let mut g_hi: Vec<i64> = Vec::with_capacity(keys.len());
        for key in &keys {
            let group = &pending_by_key[key];
            let upper = group.probes.iter().map(|p| p.search_hi).max().unwrap();
            let lower = group.probes.iter().map(|p| p.visit_from).min().unwrap();
            let chunk_lo = lower.max(upper.saturating_sub(group.chunk_ms));
            g_lo.push(chunk_lo);
            g_hi.push(upper);
        }

        let found_map = fetch(&keys, &g_lo, &g_hi).await?;

        for (pos, key) in keys.into_iter().enumerate() {
            let chunk_lo = g_lo[pos];
            let upper = g_hi[pos];
            let group = pending_by_key.get_mut(&key).unwrap();
            if let Some((val, raw_s_ts)) = found_map.get(&pos).copied() {
                // Clamp sub-ms rounding so strictly-older SQL hits (`ts < hi_ts`) always
                // make strict progress against millisecond `search_hi` bounds.
                let s_ts = raw_s_ts.min(upper.saturating_sub(1));
                group.probes.retain(|p| {
                    if s_ts < p.search_hi {
                        if p.visit_from <= s_ts {
                            answers.insert(p.idx, (val, raw_s_ts));
                        }
                        false
                    } else {
                        true
                    }
                });
                group.chunk_ms = FALLBACK_CHUNK_MS;
            } else {
                group.probes.retain_mut(|p| {
                    p.search_hi = p.search_hi.min(chunk_lo);
                    p.visit_from < p.search_hi
                });
                group.chunk_ms = group.chunk_ms.saturating_mul(2);
            }
            if group.probes.is_empty() {
                pending_by_key.remove(&key);
            }
        }
    }
    Ok(())
}

async fn load_devices_meta_tx(
    tx: &tokio_postgres::Transaction<'_>,
    scope: DeviceLoadScope,
    caller: &PlacementCaller,
) -> Result<Vec<RawDeviceMeta>, StoreError> {
    let rows = match scope {
        DeviceLoadScope::One(did) => {
            tx.query(
                "SELECT d.id,
                        (extract(epoch FROM date_trunc('milliseconds', d.created_at)) * 1000)::bigint,
                        d.lifecycle,
                        d.site_id,
                        d.room_id,
                        (extract(epoch FROM date_trunc('milliseconds', r.removed_at)) * 1000)::bigint,
                        r.provenance
                 FROM app.devices d
                 LEFT JOIN app.device_removals r ON r.device_id = d.id
                 WHERE d.id = $1
                 ORDER BY d.id",
                &[&did.0],
            )
            .await?
        }
        DeviceLoadScope::ForPlace {
            place,
            after_device,
        } => {
            let after_id = after_device.map_or(0_i64, |d| d.0);
            match place {
                PlaceFilter::Site(sid) => {
                    tx.query(
                        "SELECT d.id,
                                (extract(epoch FROM date_trunc('milliseconds', d.created_at)) * 1000)::bigint,
                                d.lifecycle,
                                d.site_id,
                                d.room_id,
                                (extract(epoch FROM date_trunc('milliseconds', r.removed_at)) * 1000)::bigint,
                                r.provenance
                         FROM app.devices d
                         LEFT JOIN app.device_removals r ON r.device_id = d.id
                         WHERE d.id > $1
                           AND (
                               d.site_id = $2
                               OR EXISTS (
                                   SELECT 1 FROM app.device_placements p
                                   WHERE p.device_id = d.id AND p.site_id = $2
                               )
                           )
                         ORDER BY d.id",
                        &[&after_id, &sid.0],
                    )
                    .await?
                }
                PlaceFilter::Room(sid, rid) => {
                    tx.query(
                        "SELECT d.id,
                                (extract(epoch FROM date_trunc('milliseconds', d.created_at)) * 1000)::bigint,
                                d.lifecycle,
                                d.site_id,
                                d.room_id,
                                (extract(epoch FROM date_trunc('milliseconds', r.removed_at)) * 1000)::bigint,
                                r.provenance
                         FROM app.devices d
                         LEFT JOIN app.device_removals r ON r.device_id = d.id
                         WHERE d.id > $1
                           AND (
                               (d.site_id = $2 AND d.room_id = $3)
                               OR EXISTS (
                                   SELECT 1 FROM app.device_placements p
                                   WHERE p.device_id = d.id
                                     AND p.site_id = $2
                                     AND p.room_id = $3
                               )
                           )
                         ORDER BY d.id",
                        &[&after_id, &sid.0, &rid.0],
                    )
                    .await?
                }
                PlaceFilter::Direct(sid) => {
                    tx.query(
                        "SELECT d.id,
                                (extract(epoch FROM date_trunc('milliseconds', d.created_at)) * 1000)::bigint,
                                d.lifecycle,
                                d.site_id,
                                d.room_id,
                                (extract(epoch FROM date_trunc('milliseconds', r.removed_at)) * 1000)::bigint,
                                r.provenance
                         FROM app.devices d
                         LEFT JOIN app.device_removals r ON r.device_id = d.id
                         WHERE d.id > $1
                           AND (
                               (d.site_id = $2 AND d.room_id IS NULL)
                               OR EXISTS (
                                   SELECT 1 FROM app.device_placements p
                                   WHERE p.device_id = d.id
                                     AND p.site_id = $2
                                     AND p.room_id IS NULL
                               )
                           )
                         ORDER BY d.id",
                        &[&after_id, &sid.0],
                    )
                    .await?
                }
                PlaceFilter::Unassigned => {
                    tx.query(
                        "SELECT d.id,
                                (extract(epoch FROM date_trunc('milliseconds', d.created_at)) * 1000)::bigint,
                                d.lifecycle,
                                d.site_id,
                                d.room_id,
                                (extract(epoch FROM date_trunc('milliseconds', r.removed_at)) * 1000)::bigint,
                                r.provenance
                         FROM app.devices d
                         LEFT JOIN app.device_removals r ON r.device_id = d.id
                         WHERE d.id > $1
                         ORDER BY d.id",
                        &[&after_id],
                    )
                    .await?
                }
            }
        }
    };

    Ok(filter_device_meta_rows(&rows, caller))
}

async fn load_placements_and_unknowns_tx(
    tx: &tokio_postgres::Transaction<'_>,
    device_ids: &[i64],
) -> Result<
    (
        BTreeMap<DeviceId, Vec<RawPlacementRow>>,
        BTreeMap<DeviceId, Vec<(UnixMillis, UnixMillis)>>,
    ),
    StoreError,
> {
    if device_ids.is_empty() {
        return Ok((BTreeMap::new(), BTreeMap::new()));
    }
    let mut placements: BTreeMap<DeviceId, Vec<RawPlacementRow>> = BTreeMap::new();
    for row in tx
        .query(
            "SELECT device_id, site_id, room_id,
                    (extract(epoch FROM date_trunc('milliseconds', from_at)) * 1000)::bigint,
                    (extract(epoch FROM date_trunc('milliseconds', to_at)) * 1000)::bigint,
                    from_revision, to_revision, provenance
             FROM app.device_placements
             WHERE device_id = ANY($1)
             ORDER BY device_id, from_at",
            &[&device_ids],
        )
        .await?
    {
        let did = DeviceId(row.get(0));
        placements.entry(did).or_default().push(RawPlacementRow {
            site_id: SiteId(row.get(1)),
            room_id: row.get::<_, Option<i64>>(2).map(RoomId),
            from_at: row.get(3),
            to_at: row.get(4),
            from_revision: row.get(5),
            to_revision: row.get(6),
            provenance: row.get(7),
        });
    }

    let mut unknowns: BTreeMap<DeviceId, Vec<(UnixMillis, UnixMillis)>> = BTreeMap::new();
    for row in tx
        .query(
            "SELECT device_id,
                    (extract(epoch FROM date_trunc('milliseconds', from_at)) * 1000)::bigint,
                    (extract(epoch FROM date_trunc('milliseconds', to_at)) * 1000)::bigint
             FROM app.placement_unknown
             WHERE device_id = ANY($1)
             ORDER BY device_id, from_at",
            &[&device_ids],
        )
        .await?
    {
        unknowns
            .entry(DeviceId(row.get(0)))
            .or_default()
            .push((row.get(1), row.get(2)));
    }

    Ok((placements, unknowns))
}

#[derive(Clone, Debug)]
struct DbCapability {
    device_id: DeviceId,
    endpoint: u16,
    series: SeriesId,
    capability: String,
    unit: Option<String>,
    readable: bool,
    reported: bool,
}

async fn load_device_capabilities_tx(
    tx: &tokio_postgres::Transaction<'_>,
    device_ids: &[i64],
) -> Result<BTreeMap<DeviceId, Vec<DbCapability>>, StoreError> {
    if device_ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut out: BTreeMap<DeviceId, Vec<DbCapability>> = BTreeMap::new();
    for row in tx
        .query(
            "SELECT id, device_id, endpoint, cluster, attribute, extension, unit, readable, fidelity
             FROM app.capabilities
             WHERE device_id = ANY($1)
             ORDER BY device_id, endpoint, id",
            &[&device_ids],
        )
        .await?
    {
        let cluster: Option<i64> = row.get(3);
        let attribute: Option<i64> = row.get(4);
        let extension: Option<String> = row.get(5);
        let cap_id = match (cluster, attribute, extension) {
            (Some(c), Some(a), None) => CapabilityId::Matter {
                cluster: u32::try_from(c).map_err(corrupt)?,
                attribute: u32::try_from(a).map_err(corrupt)?,
            },
            (None, None, Some(ext)) => CapabilityId::extension(&ext).map_err(corrupt)?,
            _ => return Err(corrupt("invalid capability identity")),
        };
        let did = DeviceId(row.get(1));
        let ep = u16::try_from(row.get::<_, i32>(2)).map_err(corrupt)?;
        out.entry(did).or_default().push(DbCapability {
            device_id: did,
            endpoint: ep,
            series: SeriesId(row.get(0)),
            capability: cap_id.to_string(),
            unit: row.get(6),
            readable: row.get(7),
            reported: row.get::<_, &str>(8) == "reported",
        });
    }
    Ok(out)
}

fn cap_is_readable(
    cap: &DbCapability,
    retired: bool,
    allowed_active_caps: Option<&BTreeMap<DeviceId, BTreeSet<(u16, String)>>>,
) -> bool {
    if !cap.readable {
        return false;
    }
    if retired {
        return true;
    }
    match allowed_active_caps {
        Some(map) => map
            .get(&cap.device_id)
            .is_some_and(|set| set.contains(&(cap.endpoint, cap.capability.clone()))),
        None => true,
    }
}

fn parse_audit_row(row: &tokio_postgres::Row) -> Result<LocationAuditEvent, LocationStoreError> {
    let target = match (
        row.get::<_, Option<String>>(6),
        row.get::<_, Option<i64>>(7),
    ) {
        (Some(kind), Some(id)) => Some(LocationAuditTarget { kind, id }),
        (None, None) => None,
        _ => return Err(corrupt("partial location_audit target").into()),
    };
    let before = row
        .get::<_, Option<String>>(8)
        .map(|raw| serde_json::from_str::<LocationAuditSnapshot>(&raw))
        .transpose()
        .map_err(corrupt)?;
    let after = row
        .get::<_, Option<String>>(9)
        .map(|raw| serde_json::from_str::<LocationAuditSnapshot>(&raw))
        .transpose()
        .map_err(corrupt)?;
    Ok(LocationAuditEvent {
        seq: row.get(0),
        at: row.get(1),
        principal: row.get(2),
        outcome: row.get(3),
        op: row.get(4),
        revision: row.get(5),
        target,
        before,
        after,
        reason: row.get(10),
    })
}

impl Store {
    /// Load one consistent repeatable-read snapshot of revision, sites, rooms
    /// and durable non-removed device placements.
    pub async fn locations_snapshot(&self) -> Result<LocationSnapshot, LocationStoreError> {
        let mut client = self.app.get().await?;
        let tx = client
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await?;
        let revision: i64 = tx
            .query_one(
                "SELECT revision FROM app.location_revision WHERE singleton = 1",
                &[],
            )
            .await?
            .get(0);
        let catalog = load_catalog_tx(&tx).await?;
        tx.commit().await?;
        Ok(LocationSnapshot { revision, catalog })
    }

    /// Execute one location change transactionally with compare-and-set on the
    /// singleton revision row and atomic append to `app.location_audit`.
    pub async fn apply_location_change(
        &self,
        principal: &Principal,
        expected_revision: i64,
        change: &LocationChange,
    ) -> Result<LocationMutation, LocationStoreError> {
        self.apply_location_change_at(principal, expected_revision, change, PlacementClock::System)
            .await
    }

    /// Execute one location change with an explicit placement clock (used by pinned tests).
    pub async fn apply_location_change_at(
        &self,
        principal: &Principal,
        expected_revision: i64,
        change: &LocationChange,
        clock: PlacementClock,
    ) -> Result<LocationMutation, LocationStoreError> {
        if let LocationChange::PlaceMany { placements } = change {
            let m = self
                .place_many_at(principal, expected_revision, placements, clock)
                .await?;
            return Ok(LocationMutation {
                revision: m.revision,
                changed: m.changed,
                id: m.id,
            });
        }

        let mut client = self.app.get().await?;
        let tx = client
            .build_transaction()
            .isolation_level(IsolationLevel::ReadCommitted)
            .start()
            .await?;

        // 1. Lock singleton revision row FOR UPDATE.
        let locked_revision: i64 = tx
            .query_one(
                "SELECT revision FROM app.location_revision WHERE singleton = 1 FOR UPDATE",
                &[],
            )
            .await?
            .get(0);

        // 2. Compare submitted revision before evaluating a no-op.
        if expected_revision != locked_revision {
            return Err(LocationStoreError::StaleRevision);
        }

        // 3. Lock target device row FOR UPDATE (when placing) and recheck durability/removal.
        if let LocationChange::Place { device_id, .. } = change {
            let row = tx
                .query_opt(
                    "SELECT lifecycle FROM app.devices WHERE id = $1 FOR UPDATE",
                    &[&device_id.0],
                )
                .await?;
            match row {
                None => return Err(LocationStoreError::RegistrationPending),
                Some(row) if row.get::<_, &str>(0) == "removed" => {
                    return Err(LocationStoreError::NotFound("device not found"));
                }
                Some(_) => {}
            }
        }

        // Load catalog after locking and run pure plan_change.
        let catalog = load_catalog_tx(&tx).await?;
        let delta = match plan_change(&catalog, change)? {
            PlanOutcome::NoOp { id } => {
                // 4. Unchanged: no DML, no revision bump, no audit insert.
                tx.rollback().await?;
                return Ok(LocationMutation {
                    revision: locked_revision,
                    changed: false,
                    id,
                });
            }
            PlanOutcome::Apply(delta) => delta,
        };

        if locked_revision >= MAX_SAFE_INT {
            return Err(LocationStoreError::Limit("location revision limit reached"));
        }
        let next_revision = locked_revision + 1;
        let mut audit_at: Option<UnixMillis> = None;

        let (op, target_kind, target_id, before, after) = match delta {
            LocationDelta::CreateSite { name } => {
                let id: i64 = tx
                    .query_one(
                        "INSERT INTO app.sites (name) VALUES ($1) RETURNING id",
                        &[&name.as_str()],
                    )
                    .await?
                    .get(0);
                (
                    "create_site",
                    "site",
                    id,
                    None,
                    Some(site_snapshot(SiteId(id), &name)),
                )
            }
            LocationDelta::RenameSite {
                site_id,
                before,
                after,
            } => {
                tx.execute(
                    "UPDATE app.sites SET name = $2 WHERE id = $1",
                    &[&site_id.0, &after.as_str()],
                )
                .await?;
                (
                    "rename_site",
                    "site",
                    site_id.0,
                    Some(site_snapshot(site_id, &before)),
                    Some(site_snapshot(site_id, &after)),
                )
            }
            LocationDelta::DeleteSite { site_id, before } => {
                tx.execute("DELETE FROM app.sites WHERE id = $1", &[&site_id.0])
                    .await?;
                (
                    "delete_site",
                    "site",
                    site_id.0,
                    Some(site_snapshot(site_id, &before)),
                    None,
                )
            }
            LocationDelta::CreateRoom {
                site_id,
                site_name,
                name,
            } => {
                let id: i64 = tx
                    .query_one(
                        "INSERT INTO app.rooms (site_id, name) VALUES ($1, $2) RETURNING id",
                        &[&site_id.0, &name.as_str()],
                    )
                    .await?
                    .get(0);
                (
                    "create_room",
                    "room",
                    id,
                    None,
                    Some(room_snapshot(site_id, &site_name, RoomId(id), &name)),
                )
            }
            LocationDelta::RenameRoom {
                room_id,
                site_id,
                site_name,
                before,
                after,
            } => {
                tx.execute(
                    "UPDATE app.rooms SET name = $2 WHERE id = $1",
                    &[&room_id.0, &after.as_str()],
                )
                .await?;
                (
                    "rename_room",
                    "room",
                    room_id.0,
                    Some(room_snapshot(site_id, &site_name, room_id, &before)),
                    Some(room_snapshot(site_id, &site_name, room_id, &after)),
                )
            }
            LocationDelta::DeleteRoom {
                room_id,
                site_id,
                site_name,
                before,
            } => {
                tx.execute("DELETE FROM app.rooms WHERE id = $1", &[&room_id.0])
                    .await?;
                (
                    "delete_room",
                    "room",
                    room_id.0,
                    Some(room_snapshot(site_id, &site_name, room_id, &before)),
                    None,
                )
            }
            LocationDelta::Place {
                device_id,
                before,
                after,
            } => {
                let eff_at = compute_effective_instant(&tx, &[device_id.0], clock).await?;
                audit_at = Some(eff_at);
                let site_col = after.site_id().map(|s| s.0);
                let room_col = after.room_id().map(|r| r.0);
                tx.execute(
                    "UPDATE app.devices SET site_id = $2, room_id = $3 WHERE id = $1",
                    &[&device_id.0, &site_col, &room_col],
                )
                .await?;
                write_placement_interval(&tx, device_id, after, eff_at, next_revision).await?;
                (
                    "place",
                    "device",
                    device_id.0,
                    Some(placement_snapshot(&catalog, before)?),
                    Some(placement_snapshot(&catalog, after)?),
                )
            }
            LocationDelta::PlaceMany(_) => unreachable!("handled above"),
        };

        tx.execute(
            "UPDATE app.location_revision SET revision = $1 WHERE singleton = 1",
            &[&next_revision],
        )
        .await?;
        insert_success_audit(
            &tx,
            &SuccessAuditRow {
                at: audit_at,
                principal,
                op,
                revision: next_revision,
                target_kind,
                target_id,
                before: before.as_ref(),
                after: after.as_ref(),
                reason: None,
            },
        )
        .await?;

        // 5. Commit before replying.
        tx.commit().await?;
        Ok(LocationMutation {
            revision: next_revision,
            changed: true,
            id: target_id,
        })
    }

    /// Atomically place 1–64 devices in one transaction with one revision check,
    /// one effective instant, and one consecutive revision/audit row per changed device
    /// in ascending device ID order (Contract C4).
    pub async fn place_many(
        &self,
        principal: &Principal,
        expected_revision: i64,
        placements: &[PlaceEntry],
    ) -> Result<PlaceManyMutation, LocationStoreError> {
        self.place_many_at(
            principal,
            expected_revision,
            placements,
            PlacementClock::System,
        )
        .await
    }

    /// `place_many` with an explicit placement clock (used by pinned tests).
    pub async fn place_many_at(
        &self,
        principal: &Principal,
        expected_revision: i64,
        placements: &[PlaceEntry],
        clock: PlacementClock,
    ) -> Result<PlaceManyMutation, LocationStoreError> {
        if placements.is_empty() {
            return Err(LocationStoreError::InvalidBatch(
                "placements must contain between 1 and 64 entries",
            ));
        }
        if placements.len() > MAX_PLACE_MANY {
            return Err(LocationStoreError::InvalidBatch(
                "placements must contain at most 64 entries",
            ));
        }
        let mut sorted_ids: Vec<i64> = Vec::with_capacity(placements.len());
        let mut seen = BTreeSet::new();
        for entry in placements {
            if !seen.insert(entry.device_id) {
                return Err(LocationStoreError::InvalidBatch(
                    "duplicate device_id in placements",
                ));
            }
            sorted_ids.push(entry.device_id.0);
        }
        sorted_ids.sort_unstable();

        let mut client = self.app.get().await?;
        let tx = client
            .build_transaction()
            .isolation_level(IsolationLevel::ReadCommitted)
            .start()
            .await?;

        // 1. Lock singleton revision row FOR UPDATE.
        let locked_revision: i64 = tx
            .query_one(
                "SELECT revision FROM app.location_revision WHERE singleton = 1 FOR UPDATE",
                &[],
            )
            .await?
            .get(0);

        // 2. Check expected revision once before anything else.
        if expected_revision != locked_revision {
            return Err(LocationStoreError::StaleRevision);
        }

        // 3. Lock target device rows in ascending ID order.
        let locked_rows = tx
            .query(
                "SELECT id, lifecycle FROM app.devices WHERE id = ANY($1) ORDER BY id FOR UPDATE",
                &[&sorted_ids],
            )
            .await?;
        let mut lifecycles: BTreeMap<i64, String> = BTreeMap::new();
        for row in locked_rows {
            lifecycles.insert(row.get(0), row.get(1));
        }
        for &did in &sorted_ids {
            match lifecycles.get(&did).map(String::as_str) {
                None => return Err(LocationStoreError::RegistrationPending),
                Some("removed") => return Err(LocationStoreError::NotFound("device not found")),
                Some(_) => {}
            }
        }

        // 4. Load catalog under lock and validate every entry with pure plan_place_many.
        let catalog = load_catalog_tx(&tx).await?;
        let plan = plan_place_many(&catalog, placements)?;

        if plan.moved.is_empty() {
            tx.rollback().await?;
            return Ok(PlaceManyMutation {
                revision: locked_revision,
                changed: false,
                id: plan.id,
                moved: Vec::new(),
                unchanged: plan.unchanged,
                effective_at: None,
            });
        }

        let moved_count = i64::try_from(plan.moved.len()).expect("batch <= 64");
        if locked_revision > MAX_SAFE_INT - moved_count {
            return Err(LocationStoreError::Limit("location revision limit reached"));
        }

        let changed_ids: Vec<i64> = plan.moved.iter().map(|d| d.device_id.0).collect();
        let eff_at = compute_effective_instant(&tx, &changed_ids, clock).await?;

        let mut next_revision = locked_revision;
        let mut moved_out = Vec::with_capacity(plan.moved.len());
        for delta in &plan.moved {
            next_revision += 1;
            let site_col = delta.after.site_id().map(|s| s.0);
            let room_col = delta.after.room_id().map(|r| r.0);
            tx.execute(
                "UPDATE app.devices SET site_id = $2, room_id = $3 WHERE id = $1",
                &[&delta.device_id.0, &site_col, &room_col],
            )
            .await?;
            write_placement_interval(&tx, delta.device_id, delta.after, eff_at, next_revision)
                .await?;
            let before_snap = placement_snapshot(&catalog, delta.before)?;
            let after_snap = placement_snapshot(&catalog, delta.after)?;
            insert_success_audit(
                &tx,
                &SuccessAuditRow {
                    at: Some(eff_at),
                    principal,
                    op: "place",
                    revision: next_revision,
                    target_kind: "device",
                    target_id: delta.device_id.0,
                    before: Some(&before_snap),
                    after: Some(&after_snap),
                    reason: None,
                },
            )
            .await?;
            moved_out.push(MovedDevice {
                device_id: delta.device_id,
                from: delta.before,
            });
        }

        tx.execute(
            "UPDATE app.location_revision SET revision = $1 WHERE singleton = 1",
            &[&next_revision],
        )
        .await?;
        tx.commit().await?;

        Ok(PlaceManyMutation {
            revision: next_revision,
            changed: true,
            id: plan.id,
            moved: moved_out,
            unchanged: plan.unchanged,
            effective_at: Some(eff_at),
        })
    }

    /// Retire a pairing with an explicit placement clock (used by pinned tests).
    pub async fn retire_at(
        &self,
        p: &Pairing,
        token: &str,
        actor: &Principal,
        clock: PlacementClock,
    ) -> Result<(), StoreError> {
        let mut client = self.app.get().await?;
        let tx = client.transaction().await?;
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
        Self::retire_locations_in_tx_at(&tx, &p.instance, actor, clock).await?;
        tx.commit().await?;
        Ok(())
    }

    /// C1: Read placement spans for one device or one place.
    pub async fn placement_spans(
        &self,
        query: &PlacementsQuery,
    ) -> Result<PlacementsResult, LocationStoreError> {
        let mut client = self.app.get().await?;
        let tx = client
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await?;

        let (known_since, cutover_at) = load_history_start_tx(&tx).await?;
        let catalog = load_catalog_tx(&tx).await?;
        let reader_proj = match &query.caller {
            PlacementCaller::Admin { .. } => None,
            PlacementCaller::Reader {
                visible_active_devices,
            } => Some(ReaderProjection::from_catalog(
                &catalog,
                visible_active_devices,
            )),
        };
        let is_admin = reader_proj.is_none();

        let win_from = query.from.unwrap_or(known_since);
        let win_to = query.to.unwrap_or(query.now);
        if win_from >= win_to {
            return Err(LocationStoreError::InvalidQuery(
                "`from` must be before `to`",
            ));
        }

        let (load_scope, device_filter, place_filter) = match query.target {
            PlacementsTarget::Device(did) => (DeviceLoadScope::One(did), Some(did), None),
            PlacementsTarget::Place(pf) => {
                validate_place_exists(&catalog, pf, reader_proj.as_ref())?;
                (
                    DeviceLoadScope::ForPlace {
                        place: pf,
                        after_device: None,
                    },
                    None,
                    Some(pf),
                )
            }
        };

        let devices = load_devices_meta_tx(&tx, load_scope, &query.caller).await?;
        if device_filter.is_some() && devices.is_empty() {
            return Err(LocationStoreError::NotFound("device not found"));
        }

        let dev_ids: Vec<i64> = devices.iter().map(|d| d.id.0).collect();
        let (placements_map, unknowns_map) = load_placements_and_unknowns_tx(&tx, &dev_ids).await?;

        let mut spans: Vec<PlacementSpan> = Vec::new();
        let mut any_lifetime_unassigned = false;
        for dev in &devices {
            let p_rows = placements_map
                .get(&dev.id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let u_rows = unknowns_map.get(&dev.id).map(Vec::as_slice).unwrap_or(&[]);
            let timeline = build_device_timeline(
                dev,
                p_rows,
                u_rows,
                known_since,
                cutover_at,
                reader_proj.as_ref(),
            );
            if matches!(place_filter, Some(PlaceFilter::Unassigned))
                && timeline
                    .iter()
                    .any(|s| s.kind == PlacementSpanKind::Unassigned)
            {
                any_lifetime_unassigned = true;
            }

            match query.target {
                PlacementsTarget::Device(_) => {
                    // Whole device timeline clipped to [max(win_from, created_at), min(win_to, life_end)).
                    for span in timeline {
                        if !spans_overlap_window(span.from, span.to, win_from, win_to) {
                            continue;
                        }
                        let clipped_from = span.from.max(win_from);
                        let clipped_to = span.to.map(|t| t.min(win_to));
                        if let Some(te) = clipped_to
                            && clipped_from >= te
                        {
                            continue;
                        }
                        let (from_rev, to_rev) =
                            if is_admin && span.kind == PlacementSpanKind::Placed {
                                (
                                    Some(if span.since_at_least {
                                        None
                                    } else {
                                        span.from_revision
                                    }),
                                    Some(span.to_revision),
                                )
                            } else {
                                (None, None)
                            };
                        spans.push(PlacementSpan {
                            device_id: dev.id,
                            retired: dev.retired,
                            kind: span.kind,
                            site_id: span.site_id,
                            room_id: span.room_id,
                            from: clipped_from,
                            to: clipped_to,
                            since_at_least: span.since_at_least,
                            from_revision: from_rev,
                            to_revision: to_rev,
                        });
                    }
                }
                PlacementsTarget::Place(pf) => {
                    let effective_timeline = match pf {
                        PlaceFilter::Site(sid) => coalesce_site_spans(&timeline, sid),
                        _ => timeline,
                    };
                    for span in effective_timeline {
                        if !span_matches_place(&span, pf) {
                            continue;
                        }
                        if !spans_overlap_window(span.from, span.to, win_from, win_to) {
                            continue;
                        }
                        let (from_rev, to_rev) =
                            if is_admin && span.kind == PlacementSpanKind::Placed {
                                (
                                    Some(if span.since_at_least {
                                        None
                                    } else {
                                        span.from_revision
                                    }),
                                    Some(span.to_revision),
                                )
                            } else {
                                (None, None)
                            };
                        spans.push(PlacementSpan {
                            device_id: dev.id,
                            retired: dev.retired,
                            kind: span.kind,
                            site_id: span.site_id,
                            room_id: span.room_id,
                            from: span.from,
                            to: span.to,
                            since_at_least: span.since_at_least,
                            from_revision: from_rev,
                            to_revision: to_rev,
                        });
                    }
                }
            }
        }

        let place_occ = match (place_filter, is_admin) {
            (Some(pf), true) => {
                let ever: bool = match pf {
                    PlaceFilter::Site(sid) => tx
                        .query_one(
                            "SELECT EXISTS (SELECT 1 FROM app.device_placements WHERE site_id = $1)",
                            &[&sid.0],
                        )
                        .await?
                        .get(0),
                    PlaceFilter::Room(sid, rid) => tx
                        .query_one(
                            "SELECT EXISTS (SELECT 1 FROM app.device_placements WHERE site_id = $1 AND room_id = $2)",
                            &[&sid.0, &rid.0],
                        )
                        .await?
                        .get(0),
                    PlaceFilter::Direct(sid) => tx
                        .query_one(
                            "SELECT EXISTS (SELECT 1 FROM app.device_placements WHERE site_id = $1 AND room_id IS NULL)",
                            &[&sid.0],
                        )
                        .await?
                        .get(0),
                    PlaceFilter::Unassigned => {
                        // True iff any device has a proven lifetime unassigned span (independent
                        // of the requested window, and never counting removed devices whose entire
                        // past is unknown).
                        any_lifetime_unassigned
                    }
                };
                Some(PlaceOccupancy {
                    ever_occupied: ever,
                })
            }
            _ => None,
        };

        tx.commit().await?;

        let truncated = spans.len() > MAX_PLACEMENT_SPANS;
        if truncated {
            // Keep the newest 1,000 spans (by `from` DESC, then `device_id` DESC).
            spans.sort_by(|a, b| {
                b.from
                    .cmp(&a.from)
                    .then_with(|| b.device_id.cmp(&a.device_id))
            });
            spans.truncate(MAX_PLACEMENT_SPANS);
        }
        spans.sort_by(|a, b| {
            a.device_id
                .cmp(&b.device_id)
                .then_with(|| a.from.cmp(&b.from))
        });

        Ok(PlacementsResult {
            known_since,
            from: win_from,
            to: win_to,
            spans,
            place: place_occ,
            truncated,
        })
    }

    /// C2 bucket mode: location-clipped, ratio-aware bucket averages/min/max and `peak_at`.
    pub async fn place_buckets(
        &self,
        query: &PlaceBucketsQuery,
    ) -> Result<PlaceBucketsResult, LocationStoreError> {
        let mut client = self.app.get().await?;
        let tx = client
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await?;

        let (known_since, cutover_at) = load_history_start_tx(&tx).await?;
        let catalog = load_catalog_tx(&tx).await?;
        let reader_proj = match &query.caller {
            PlacementCaller::Admin { .. } => None,
            PlacementCaller::Reader {
                visible_active_devices,
            } => Some(ReaderProjection::from_catalog(
                &catalog,
                visible_active_devices,
            )),
        };
        validate_place_exists(&catalog, query.place, reader_proj.as_ref())?;

        struct CandidateDevice {
            meta: RawDeviceMeta,
            current: bool,
            visits: Vec<VisitBounds>,
            unknown: Vec<UnknownBounds>,
        }

        // Load candidate devices and their placement histories in bounded batches, stopping
        // as soon as we have collected `MAX_TELEMETRY_DEVICES + 1` qualifying matches so
        // large places (and `unassigned`) never load full histories past the page cursor.
        let mut candidates: Vec<CandidateDevice> = Vec::new();
        let mut scan_after = query.after_device.map_or(0_i64, |d| d.0);
        'batch_loop: loop {
            let (batch, last_raw_id, has_more) = load_devices_meta_batch_tx(
                &tx,
                query.place,
                scan_after,
                DEVICE_CANDIDATE_BATCH_SIZE,
                &query.caller,
            )
            .await?;
            let Some(last_id) = last_raw_id else {
                break;
            };
            scan_after = last_id;

            if !batch.is_empty() {
                let batch_ids: Vec<i64> = batch.iter().map(|d| d.id.0).collect();
                let (placements_map, unknowns_map) =
                    load_placements_and_unknowns_tx(&tx, &batch_ids).await?;
                for dev in batch {
                    let p_rows = placements_map
                        .get(&dev.id)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    let u_rows = unknowns_map.get(&dev.id).map(Vec::as_slice).unwrap_or(&[]);
                    let raw_timeline = build_device_timeline(
                        &dev,
                        p_rows,
                        u_rows,
                        known_since,
                        cutover_at,
                        reader_proj.as_ref(),
                    );
                    let timeline = match query.place {
                        PlaceFilter::Site(sid) => coalesce_site_spans(&raw_timeline, sid),
                        _ => raw_timeline,
                    };

                    let mut visits = Vec::new();
                    let mut unk_raw = Vec::new();
                    for span in &timeline {
                        if !spans_overlap_window(span.from, span.to, query.from, query.to) {
                            continue;
                        }
                        if span.kind == PlacementSpanKind::Unknown {
                            let f = span.from.max(query.from);
                            let t = span.to.map_or(query.to, |t| t.min(query.to));
                            if f < t {
                                unk_raw.push((f, t));
                            }
                        } else if span_matches_place(span, query.place) {
                            let f = span.from.max(query.from);
                            let t = match span.to {
                                Some(end) => {
                                    let clipped = end.min(query.to);
                                    if f >= clipped {
                                        continue;
                                    }
                                    Some(clipped)
                                }
                                None => {
                                    if f >= query.to {
                                        continue;
                                    }
                                    None
                                }
                            };
                            visits.push(VisitBounds { from: f, to: t });
                        }
                    }

                    let current =
                        device_is_currently_in_place(&dev, query.place, reader_proj.as_ref());
                    if !current && visits.is_empty() {
                        continue;
                    }
                    let unknown = merge_intervals(unk_raw)
                        .into_iter()
                        .map(|(from, to)| UnknownBounds { from, to })
                        .collect();
                    candidates.push(CandidateDevice {
                        meta: dev,
                        current,
                        visits,
                        unknown,
                    });
                    if candidates.len() > MAX_TELEMETRY_DEVICES {
                        break 'batch_loop;
                    }
                }
            }
            if !has_more {
                break;
            }
        }

        let next_after_device = if candidates.len() > MAX_TELEMETRY_DEVICES {
            candidates.truncate(MAX_TELEMETRY_DEVICES);
            candidates.last().map(|c| c.meta.id)
        } else {
            None
        };

        let page_ids: Vec<i64> = candidates.iter().map(|c| c.meta.id.0).collect();
        let caps_map = load_device_capabilities_tx(&tx, &page_ids).await?;

        // Build capability intervals for SQL.
        let mut cap_iv_dev: Vec<i64> = Vec::new();
        let mut cap_iv_met: Vec<i64> = Vec::new();
        let mut cap_iv_from: Vec<i64> = Vec::new();
        let mut cap_iv_to: Vec<i64> = Vec::new();

        // Build ratio intervals for SQL.
        let mut rat_iv_dev: Vec<i64> = Vec::new();
        let mut rat_iv_num: Vec<i64> = Vec::new();
        let mut rat_iv_den: Vec<i64> = Vec::new();
        let mut rat_iv_from: Vec<i64> = Vec::new();
        let mut rat_iv_to: Vec<i64> = Vec::new();

        let cap_strings: Vec<String> = query.capabilities.iter().map(ToString::to_string).collect();
        let ratio_pairs: Vec<(String, String, String)> = query
            .ratios
            .iter()
            .map(|r| {
                (
                    r.numerator.to_string(),
                    r.denominator.to_string(),
                    r.label(),
                )
            })
            .collect();

        // Track metadata per (device_id, series_id) and (device_id, num_series, den_series).
        #[derive(Clone)]
        struct CapMeta {
            endpoint: u16,
            capability: String,
            unit: Option<String>,
            order_idx: usize,
        }
        #[derive(Clone)]
        struct RatMeta {
            endpoint: u16,
            label: String,
            order_idx: usize,
        }

        let mut cap_meta: BTreeMap<(i64, i64), CapMeta> = BTreeMap::new();
        let mut rat_meta: BTreeMap<(i64, i64, i64), RatMeta> = BTreeMap::new();

        for cand in &candidates {
            if cand.visits.is_empty() {
                continue;
            }
            let Some(dev_caps) = caps_map.get(&cand.meta.id) else {
                continue;
            };
            for (idx, req_cap) in cap_strings.iter().enumerate() {
                for c in dev_caps {
                    if c.capability != *req_cap
                        || !c.reported
                        || !cap_is_readable(
                            c,
                            cand.meta.retired,
                            query.allowed_active_caps.as_ref(),
                        )
                    {
                        continue;
                    }
                    cap_meta.insert(
                        (cand.meta.id.0, c.series.0),
                        CapMeta {
                            endpoint: c.endpoint,
                            capability: c.capability.clone(),
                            unit: c.unit.clone(),
                            order_idx: idx,
                        },
                    );
                    for v in &cand.visits {
                        let vt = v.to.map_or(query.to, |t| t.min(query.to));
                        if v.from < vt {
                            cap_iv_dev.push(cand.meta.id.0);
                            cap_iv_met.push(c.series.0);
                            cap_iv_from.push(v.from);
                            cap_iv_to.push(vt);
                        }
                    }
                }
            }

            for (idx, (num_str, den_str, label)) in ratio_pairs.iter().enumerate() {
                // Match numerator and denominator on the same endpoint with identical units.
                for cn in dev_caps {
                    if cn.capability != *num_str
                        || !cn.reported
                        || !cap_is_readable(
                            cn,
                            cand.meta.retired,
                            query.allowed_active_caps.as_ref(),
                        )
                    {
                        continue;
                    }
                    for cd in dev_caps {
                        if cd.endpoint != cn.endpoint
                            || cd.capability != *den_str
                            || !cd.reported
                            || !cap_is_readable(
                                cd,
                                cand.meta.retired,
                                query.allowed_active_caps.as_ref(),
                            )
                        {
                            continue;
                        }
                        if cn.unit != cd.unit {
                            continue;
                        }
                        rat_meta.insert(
                            (cand.meta.id.0, cn.series.0, cd.series.0),
                            RatMeta {
                                endpoint: cn.endpoint,
                                label: label.clone(),
                                order_idx: idx,
                            },
                        );
                        for v in &cand.visits {
                            let vt = v.to.map_or(query.to, |t| t.min(query.to));
                            if v.from < vt {
                                rat_iv_dev.push(cand.meta.id.0);
                                rat_iv_num.push(cn.series.0);
                                rat_iv_den.push(cd.series.0);
                                rat_iv_from.push(v.from);
                                rat_iv_to.push(vt);
                            }
                        }
                    }
                }
            }
        }

        let buckets_i32 = i32::try_from(query.buckets).map_err(corrupt)?;
        let buckets_i64 = i64::from(query.buckets);

        struct SeriesAccum {
            samples: i64,
            last_at: Option<UnixMillis>,
            points: Vec<PlaceBucketPoint>,
        }

        // Run bucket aggregations with JIT disabled, Hash Join over pruned partitions
        // (avoiding repeated bitmap heap rescans of interleaved pages per series), and
        // Parallel HashAggregate (no external disk Sort or ordered array_agg). These
        // SET LOCAL flags live strictly inside this read-only transaction.
        if !cap_iv_dev.is_empty() || !rat_iv_dev.is_empty() {
            tx.batch_execute(
                "SET LOCAL jit = off; SET LOCAL enable_nestloop = off; SET LOCAL enable_sort = off;",
            )
            .await?;
        }

        // Use integer-microsecond `date_bin` (zero per-row `numeric` allocation) whenever
        // `(to - from)` divides evenly by `buckets` in microseconds, falling back to exact
        // integer bucket arithmetic otherwise.
        let exact_stride_us: Option<i64> =
            (query.to - query.from)
                .checked_mul(1_000)
                .and_then(|span_us| {
                    (span_us > 0 && span_us % buckets_i64 == 0).then_some(span_us / buckets_i64)
                });
        let win_from_ts = ms_to_system_time(query.from);

        let mut cap_points: BTreeMap<(i64, i64), SeriesAccum> = BTreeMap::new();
        if !cap_iv_dev.is_empty() {
            let cap_iv_from_ts: Vec<std::time::SystemTime> = cap_iv_from
                .iter()
                .map(|&ms| ms_to_system_time(ms))
                .collect();
            let cap_iv_to_ts: Vec<std::time::SystemTime> =
                cap_iv_to.iter().map(|&ms| ms_to_system_time(ms)).collect();
            let cap_min_from_ts = ms_to_system_time(cap_iv_from.iter().copied().min().unwrap());
            let cap_max_to_ts = ms_to_system_time(cap_iv_to.iter().copied().max().unwrap());
            let cap_unique_metrics: Vec<i64> = cap_iv_met
                .iter()
                .copied()
                .collect::<BTreeSet<i64>>()
                .into_iter()
                .collect();
            let rows = if let Some(stride_us) = exact_stride_us {
                tx.query(
                    SQL_PLACE_BUCKETS_CAP,
                    &[
                        &cap_iv_dev,
                        &cap_iv_met,
                        &cap_iv_from_ts,
                        &cap_iv_to_ts,
                        &stride_us,
                        &win_from_ts,
                        &buckets_i32,
                        &cap_min_from_ts,
                        &cap_max_to_ts,
                        &cap_unique_metrics,
                    ],
                )
                .await?
            } else {
                tx.query(
                    SQL_PLACE_BUCKETS_CAP_GENERIC,
                    &[
                        &cap_iv_dev,
                        &cap_iv_met,
                        &cap_iv_from_ts,
                        &cap_iv_to_ts,
                        &query.from,
                        &query.to,
                        &buckets_i64,
                        &buckets_i32,
                        &cap_min_from_ts,
                        &cap_max_to_ts,
                        &cap_unique_metrics,
                    ],
                )
                .await?
            };

            for row in rows {
                let did: i64 = row.get(0);
                let mid: i64 = row.get(1);
                let index = u32::try_from(row.get::<_, i32>(2)).map_err(corrupt)?;
                let n: i64 = row.get(6);
                let last_ts: i64 = row.get(8);
                let entry = cap_points.entry((did, mid)).or_insert(SeriesAccum {
                    samples: 0,
                    last_at: None,
                    points: Vec::new(),
                });
                entry.samples += n;
                entry.last_at = Some(entry.last_at.map_or(last_ts, |cur| cur.max(last_ts)));
                entry.points.push(PlaceBucketPoint {
                    index,
                    avg: row.get(3),
                    min: row.get(4),
                    max: row.get(5),
                    n,
                    peak_at: row.get(7),
                });
            }
            for acc in cap_points.values_mut() {
                acc.points.sort_by_key(|p| p.index);
            }
        }

        // Execute ratio bucket query: join numerator and denominator directly on pruned
        // partitions before clipping against intervals (join_collapse_limit = 1), then
        // aggregate in Parallel HashAggregate with tie-breaking max(ARRAY[ratio, ts_ms]).
        let mut rat_points: BTreeMap<(i64, i64, i64), SeriesAccum> = BTreeMap::new();
        if !rat_iv_dev.is_empty() {
            tx.batch_execute("SET LOCAL join_collapse_limit = 1;")
                .await?;
            let rat_iv_from_ts: Vec<std::time::SystemTime> = rat_iv_from
                .iter()
                .map(|&ms| ms_to_system_time(ms))
                .collect();
            let rat_iv_to_ts: Vec<std::time::SystemTime> =
                rat_iv_to.iter().map(|&ms| ms_to_system_time(ms)).collect();
            let rat_min_from_ts = ms_to_system_time(rat_iv_from.iter().copied().min().unwrap());
            let rat_max_to_ts = ms_to_system_time(rat_iv_to.iter().copied().max().unwrap());
            let rat_unique_nums: Vec<i64> = rat_iv_num
                .iter()
                .copied()
                .collect::<BTreeSet<i64>>()
                .into_iter()
                .collect();
            let rat_unique_dens: Vec<i64> = rat_iv_den
                .iter()
                .copied()
                .collect::<BTreeSet<i64>>()
                .into_iter()
                .collect();
            let rows = if let Some(stride_us) = exact_stride_us {
                tx.query(
                    SQL_PLACE_BUCKETS_RATIO,
                    &[
                        &rat_iv_dev,
                        &rat_iv_num,
                        &rat_iv_den,
                        &rat_iv_from_ts,
                        &rat_iv_to_ts,
                        &stride_us,
                        &win_from_ts,
                        &buckets_i32,
                        &rat_min_from_ts,
                        &rat_max_to_ts,
                        &rat_unique_nums,
                        &rat_unique_dens,
                    ],
                )
                .await?
            } else {
                tx.query(
                    SQL_PLACE_BUCKETS_RATIO_GENERIC,
                    &[
                        &rat_iv_dev,
                        &rat_iv_num,
                        &rat_iv_den,
                        &rat_iv_from_ts,
                        &rat_iv_to_ts,
                        &query.from,
                        &query.to,
                        &buckets_i64,
                        &buckets_i32,
                        &rat_min_from_ts,
                        &rat_max_to_ts,
                        &rat_unique_nums,
                        &rat_unique_dens,
                    ],
                )
                .await?
            };

            for row in rows {
                let did: i64 = row.get(0);
                let nmid: i64 = row.get(1);
                let dmid: i64 = row.get(2);
                let index = u32::try_from(row.get::<_, i32>(3)).map_err(corrupt)?;
                let n: i64 = row.get(7);
                let last_ts: i64 = row.get(9);
                let entry = rat_points.entry((did, nmid, dmid)).or_insert(SeriesAccum {
                    samples: 0,
                    last_at: None,
                    points: Vec::new(),
                });
                entry.samples += n;
                entry.last_at = Some(entry.last_at.map_or(last_ts, |cur| cur.max(last_ts)));
                entry.points.push(PlaceBucketPoint {
                    index,
                    avg: row.get(4),
                    min: row.get(5),
                    max: row.get(6),
                    n,
                    peak_at: row.get(8),
                });
            }
            for acc in rat_points.values_mut() {
                acc.points.sort_by_key(|p| p.index);
            }
        }

        tx.commit().await?;

        let mut out_devices = Vec::with_capacity(candidates.len());
        for cand in candidates {
            let mut series_with_key: Vec<((u8, usize, u16), PlaceTelemetrySeries)> = Vec::new();
            for (&(did, mid), meta) in &cap_meta {
                if did != cand.meta.id.0 {
                    continue;
                }
                if let Some(acc) = cap_points.remove(&(did, mid)) {
                    series_with_key.push((
                        (0, meta.order_idx, meta.endpoint),
                        PlaceTelemetrySeries {
                            kind: TelemetrySeriesKind::Capability,
                            endpoint: meta.endpoint,
                            capability: meta.capability.clone(),
                            unit: meta.unit.clone(),
                            samples: acc.samples,
                            last_at: acc.last_at,
                            points: acc.points,
                        },
                    ));
                }
            }
            for (&(did, nmid, dmid), meta) in &rat_meta {
                if did != cand.meta.id.0 {
                    continue;
                }
                if let Some(acc) = rat_points.remove(&(did, nmid, dmid)) {
                    series_with_key.push((
                        (1, meta.order_idx, meta.endpoint),
                        PlaceTelemetrySeries {
                            kind: TelemetrySeriesKind::Ratio,
                            endpoint: meta.endpoint,
                            capability: meta.label.clone(),
                            unit: None,
                            samples: acc.samples,
                            last_at: acc.last_at,
                            points: acc.points,
                        },
                    ));
                }
            }
            series_with_key.sort_by_key(|(k, _)| *k);
            let series = series_with_key.into_iter().map(|(_, s)| s).collect();
            out_devices.push(PlaceBucketDevice {
                device: cand.meta.id,
                current: cand.current,
                retired: cand.meta.retired,
                visits: cand.visits,
                unknown: cand.unknown,
                series,
            });
        }

        #[allow(clippy::cast_precision_loss)]
        let bucket_ms = (query.to - query.from) as f64 / f64::from(query.buckets);

        Ok(PlaceBucketsResult {
            place: query.place.canonical_string(),
            from: query.from,
            to: query.to,
            bucket_ms,
            devices: out_devices,
            next_after_device,
        })
    }

    /// C2 point mode: per-moment last reading at or before each `at`, inside the same visit.
    pub async fn place_points(
        &self,
        query: &PlacePointsQuery,
    ) -> Result<PlacePointsResult, LocationStoreError> {
        let mut client = self.app.get().await?;
        let tx = client
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await?;

        let (known_since, cutover_at) = load_history_start_tx(&tx).await?;
        let catalog = load_catalog_tx(&tx).await?;
        let reader_proj = match &query.caller {
            PlacementCaller::Admin { .. } => None,
            PlacementCaller::Reader {
                visible_active_devices,
            } => Some(ReaderProjection::from_catalog(
                &catalog,
                visible_active_devices,
            )),
        };
        validate_place_exists(&catalog, query.place, reader_proj.as_ref())?;

        #[derive(Clone, Copy)]
        enum MomentMembership {
            Inside(VisitBounds),
            Outside,
            Unknown,
        }

        struct CandidateDevice {
            meta: RawDeviceMeta,
            memberships: Vec<MomentMembership>,
        }

        // Load candidate devices and their placement histories in bounded batches, stopping
        // as soon as we have collected `MAX_TELEMETRY_DEVICES + 1` qualifying matches.
        let mut candidates: Vec<CandidateDevice> = Vec::new();
        let mut scan_after = query.after_device.map_or(0_i64, |d| d.0);
        'batch_loop: loop {
            let (batch, last_raw_id, has_more) = load_devices_meta_batch_tx(
                &tx,
                query.place,
                scan_after,
                DEVICE_CANDIDATE_BATCH_SIZE,
                &query.caller,
            )
            .await?;
            let Some(last_id) = last_raw_id else {
                break;
            };
            scan_after = last_id;

            if !batch.is_empty() {
                let batch_ids: Vec<i64> = batch.iter().map(|d| d.id.0).collect();
                let (placements_map, unknowns_map) =
                    load_placements_and_unknowns_tx(&tx, &batch_ids).await?;
                for dev in batch {
                    let p_rows = placements_map
                        .get(&dev.id)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    let u_rows = unknowns_map.get(&dev.id).map(Vec::as_slice).unwrap_or(&[]);
                    let raw_timeline = build_device_timeline(
                        &dev,
                        p_rows,
                        u_rows,
                        known_since,
                        cutover_at,
                        reader_proj.as_ref(),
                    );
                    let timeline = match query.place {
                        PlaceFilter::Site(sid) => coalesce_site_spans(&raw_timeline, sid),
                        _ => raw_timeline,
                    };

                    let mut any_inside = false;
                    let mut memberships = Vec::with_capacity(query.at.len());
                    for &at in &query.at {
                        // Find the unique span containing `at` (from <= at < to), if any.
                        let mut state = MomentMembership::Outside;
                        for span in &timeline {
                            if span.from <= at && span.to.is_none_or(|t| at < t) {
                                if span.kind == PlacementSpanKind::Unknown {
                                    state = MomentMembership::Unknown;
                                } else if span_matches_place(span, query.place) {
                                    state = MomentMembership::Inside(VisitBounds {
                                        from: span.from,
                                        to: span.to,
                                    });
                                    any_inside = true;
                                } else {
                                    state = MomentMembership::Outside;
                                }
                                break;
                            }
                        }
                        memberships.push(state);
                    }

                    let current =
                        device_is_currently_in_place(&dev, query.place, reader_proj.as_ref());
                    if !current && !any_inside {
                        continue;
                    }
                    candidates.push(CandidateDevice {
                        meta: dev,
                        memberships,
                    });
                    if candidates.len() > MAX_TELEMETRY_DEVICES {
                        break 'batch_loop;
                    }
                }
            }
            if !has_more {
                break;
            }
        }

        let next_after_device = if candidates.len() > MAX_TELEMETRY_DEVICES {
            candidates.truncate(MAX_TELEMETRY_DEVICES);
            candidates.last().map(|c| c.meta.id)
        } else {
            None
        };

        let page_ids: Vec<i64> = candidates.iter().map(|c| c.meta.id.0).collect();
        let caps_map = load_device_capabilities_tx(&tx, &page_ids).await?;

        let cap_strings: Vec<String> = query.capabilities.iter().map(ToString::to_string).collect();
        let ratio_pairs: Vec<(String, String, String)> = query
            .ratios
            .iter()
            .map(|r| {
                (
                    r.numerator.to_string(),
                    r.denominator.to_string(),
                    r.label(),
                )
            })
            .collect();

        // Pre-classify each requested metric per candidate device:
        // Forbidden (device has it as unreadable -> omit completely),
        // Unsupported (device lacks it -> placeholder when inside),
        // Supported(Vec<...>) (fan out by endpoint when inside).
        enum CapSupport {
            Forbidden,
            Unsupported,
            Supported(Vec<(u16, SeriesId, Option<String>, bool)>), // (endpoint, series, unit, reported)
        }
        enum RatioSupport {
            Forbidden,
            Unsupported,
            Supported(Vec<(u16, SeriesId, SeriesId, bool)>), // (endpoint, num_series, den_series, same_unit_and_reported)
        }

        let mut dev_cap_support: Vec<Vec<CapSupport>> = Vec::with_capacity(candidates.len());
        let mut dev_rat_support: Vec<Vec<RatioSupport>> = Vec::with_capacity(candidates.len());

        // Collect all SQL probes across all (moment, device, endpoint).
        let mut cap_q_idx: Vec<i32> = Vec::new();
        let mut cap_q_dev: Vec<i64> = Vec::new();
        let mut cap_q_met: Vec<i64> = Vec::new();
        let mut cap_q_vfrom: Vec<i64> = Vec::new();
        let mut cap_q_at: Vec<i64> = Vec::new();
        let mut cap_probe_key: BTreeMap<(usize, usize, usize, usize), i32> = BTreeMap::new(); // (m_idx, d_idx, req_idx, ep_idx) -> q_idx

        let mut rat_q_idx: Vec<i32> = Vec::new();
        let mut rat_q_dev: Vec<i64> = Vec::new();
        let mut rat_q_num: Vec<i64> = Vec::new();
        let mut rat_q_den: Vec<i64> = Vec::new();
        let mut rat_q_vfrom: Vec<i64> = Vec::new();
        let mut rat_q_at: Vec<i64> = Vec::new();
        let mut rat_probe_key: BTreeMap<(usize, usize, usize, usize), i32> = BTreeMap::new();

        for (d_idx, cand) in candidates.iter().enumerate() {
            let dev_caps = caps_map
                .get(&cand.meta.id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);

            let mut c_supp_list = Vec::with_capacity(cap_strings.len());
            for (req_idx, req_cap) in cap_strings.iter().enumerate() {
                let mut declared_any = false;
                let mut readable_eps = Vec::new();
                for c in dev_caps {
                    if c.capability != *req_cap {
                        continue;
                    }
                    declared_any = true;
                    if cap_is_readable(c, cand.meta.retired, query.allowed_active_caps.as_ref()) {
                        readable_eps.push((c.endpoint, c.series, c.unit.clone(), c.reported));
                    }
                }
                let supp = if !declared_any {
                    CapSupport::Unsupported
                } else if readable_eps.is_empty() {
                    CapSupport::Forbidden
                } else {
                    for (m_idx, &at) in query.at.iter().enumerate() {
                        if let MomentMembership::Inside(v) = cand.memberships[m_idx] {
                            for (ep_idx, &(_, series, _, reported)) in
                                readable_eps.iter().enumerate()
                            {
                                if reported {
                                    let q_id = i32::try_from(cap_q_idx.len()).map_err(corrupt)?;
                                    cap_q_idx.push(q_id);
                                    cap_q_dev.push(cand.meta.id.0);
                                    cap_q_met.push(series.0);
                                    cap_q_vfrom.push(v.from);
                                    cap_q_at.push(at);
                                    cap_probe_key.insert((m_idx, d_idx, req_idx, ep_idx), q_id);
                                }
                            }
                        }
                    }
                    CapSupport::Supported(readable_eps)
                };
                c_supp_list.push(supp);
            }
            dev_cap_support.push(c_supp_list);

            let mut r_supp_list = Vec::with_capacity(ratio_pairs.len());
            for (req_idx, (num_str, den_str, _)) in ratio_pairs.iter().enumerate() {
                let num_declared: Vec<&DbCapability> = dev_caps
                    .iter()
                    .filter(|c| c.capability == *num_str)
                    .collect();
                let den_declared: Vec<&DbCapability> = dev_caps
                    .iter()
                    .filter(|c| c.capability == *den_str)
                    .collect();
                let num_unreadable = !num_declared.is_empty()
                    && num_declared.iter().all(|c| {
                        !cap_is_readable(c, cand.meta.retired, query.allowed_active_caps.as_ref())
                    });
                let den_unreadable = !den_declared.is_empty()
                    && den_declared.iter().all(|c| {
                        !cap_is_readable(c, cand.meta.retired, query.allowed_active_caps.as_ref())
                    });
                let supp = if num_unreadable || den_unreadable {
                    RatioSupport::Forbidden
                } else {
                    let mut pairs = Vec::new();
                    for cn in &num_declared {
                        if !cap_is_readable(
                            cn,
                            cand.meta.retired,
                            query.allowed_active_caps.as_ref(),
                        ) {
                            continue;
                        }
                        for cd in &den_declared {
                            if cd.endpoint != cn.endpoint
                                || !cap_is_readable(
                                    cd,
                                    cand.meta.retired,
                                    query.allowed_active_caps.as_ref(),
                                )
                            {
                                continue;
                            }
                            let usable = cn.reported && cd.reported && cn.unit == cd.unit;
                            pairs.push((cn.endpoint, cn.series, cd.series, usable));
                        }
                    }
                    if pairs.is_empty() {
                        RatioSupport::Unsupported
                    } else {
                        for (m_idx, &at) in query.at.iter().enumerate() {
                            if let MomentMembership::Inside(v) = cand.memberships[m_idx] {
                                for (ep_idx, &(_, nser, dser, usable)) in pairs.iter().enumerate() {
                                    if usable {
                                        let q_id =
                                            i32::try_from(rat_q_idx.len()).map_err(corrupt)?;
                                        rat_q_idx.push(q_id);
                                        rat_q_dev.push(cand.meta.id.0);
                                        rat_q_num.push(nser.0);
                                        rat_q_den.push(dser.0);
                                        rat_q_vfrom.push(v.from);
                                        rat_q_at.push(at);
                                        rat_probe_key.insert((m_idx, d_idx, req_idx, ep_idx), q_id);
                                    }
                                }
                            }
                        }
                        RatioSupport::Supported(pairs)
                    }
                };
                r_supp_list.push(supp);
            }
            dev_rat_support.push(r_supp_list);
        }

        if !cap_q_idx.is_empty() || !rat_q_idx.is_empty() {
            // Avoid LLVM JIT compilation overhead across partitioned index-seek probes.
            tx.batch_execute("SET LOCAL jit = off;").await?;
        }

        // Two-stage bounded capability point probes:
        // Stage 1: probe [max(visit_from, at - 48h), at] via backward B-tree seek per probe
        // so runtime partition pruning opens at most 3 daily partitions + default.
        // Stage 2: shared chunk-doubling backward fallback (`resolve_pending_probes`).
        let mut cap_answers: BTreeMap<i32, (f64, UnixMillis)> = BTreeMap::new();
        if !cap_q_idx.is_empty() {
            let cap_q_fast_from: Vec<i64> = cap_q_vfrom
                .iter()
                .zip(&cap_q_at)
                .map(|(&vf, &at)| vf.max(at.saturating_sub(FAST_LOOKBACK_MS)))
                .collect();
            let cap_q_fast_from_ts: Vec<std::time::SystemTime> = cap_q_fast_from
                .iter()
                .map(|&ms| ms_to_system_time(ms))
                .collect();
            let cap_q_at_ts: Vec<std::time::SystemTime> =
                cap_q_at.iter().map(|&ms| ms_to_system_time(ms)).collect();
            let global_min_from = ms_to_system_time(cap_q_fast_from.iter().copied().min().unwrap());
            let global_max_at = ms_to_system_time(cap_q_at.iter().copied().max().unwrap());
            let rows = tx
                .query(
                    SQL_PLACE_POINTS_CAP_FAST,
                    &[
                        &cap_q_idx,
                        &cap_q_dev,
                        &cap_q_met,
                        &cap_q_fast_from_ts,
                        &cap_q_at_ts,
                        &global_min_from,
                        &global_max_at,
                    ],
                )
                .await?;
            for row in rows {
                cap_answers.insert(row.get(0), (row.get(1), row.get(2)));
            }

            let mut pending_by_key: BTreeMap<(i64, i64), PendingGroup> = BTreeMap::new();
            for i in 0..cap_q_idx.len() {
                let idx = cap_q_idx[i];
                if !cap_answers.contains_key(&idx) && cap_q_vfrom[i] < cap_q_fast_from[i] {
                    pending_by_key
                        .entry((cap_q_dev[i], cap_q_met[i]))
                        .or_insert_with(|| PendingGroup {
                            probes: Vec::new(),
                            chunk_ms: FALLBACK_CHUNK_MS,
                        })
                        .probes
                        .push(PendingProbe {
                            idx,
                            visit_from: cap_q_vfrom[i],
                            search_hi: cap_q_fast_from[i],
                        });
                }
            }

            resolve_pending_probes(&mut pending_by_key, &mut cap_answers, |keys, g_lo, g_hi| {
                let tx_ref = &tx;
                let g_idx: Vec<i32> = (0..keys.len())
                    .map(|p| i32::try_from(p).unwrap_or(i32::MAX))
                    .collect();
                let g_dev: Vec<i64> = keys.iter().map(|&(d, _)| d).collect();
                let g_met: Vec<i64> = keys.iter().map(|&(_, m)| m).collect();
                let g_lo_ts: Vec<std::time::SystemTime> =
                    g_lo.iter().map(|&ms| ms_to_system_time(ms)).collect();
                let g_hi_ts: Vec<std::time::SystemTime> =
                    g_hi.iter().map(|&ms| ms_to_system_time(ms)).collect();
                let g_min_lo = ms_to_system_time(g_lo.iter().copied().min().unwrap());
                let g_max_hi = ms_to_system_time(g_hi.iter().copied().max().unwrap());
                async move {
                    let rows = tx_ref
                        .query(
                            SQL_PLACE_POINTS_CAP_FALLBACK,
                            &[
                                &g_idx, &g_dev, &g_met, &g_lo_ts, &g_hi_ts, &g_min_lo, &g_max_hi,
                            ],
                        )
                        .await?;
                    let mut found_map: BTreeMap<usize, (f64, UnixMillis)> = BTreeMap::new();
                    for row in rows {
                        let pos = usize::try_from(row.get::<_, i32>(0)).map_err(corrupt)?;
                        found_map.insert(pos, (row.get(1), row.get(2)));
                    }
                    Ok(found_map)
                }
            })
            .await?;
        }

        // Two-stage bounded ratio point probes:
        // Stage 1: O(1) two-LATERAL aligned fast path (newest numerator sample in
        // [max(visit_from, at - 48h), at], then exact-ts denominator lookup with value > 0).
        // Any probe with a missing or <= 0 denominator at `num_ts` falls back from `num_ts`
        // (starting with a 48 h chunk); any probe with no numerator in 48 h falls back from
        // `fast_from` (starting with a 14 d chunk) via the shared `resolve_pending_probes`.
        let mut rat_answers: BTreeMap<i32, (f64, UnixMillis)> = BTreeMap::new();
        if !rat_q_idx.is_empty() {
            let rat_q_fast_from: Vec<i64> = rat_q_vfrom
                .iter()
                .zip(&rat_q_at)
                .map(|(&vf, &at)| vf.max(at.saturating_sub(FAST_LOOKBACK_MS)))
                .collect();
            let rat_q_fast_from_ts: Vec<std::time::SystemTime> = rat_q_fast_from
                .iter()
                .map(|&ms| ms_to_system_time(ms))
                .collect();
            let rat_q_at_ts: Vec<std::time::SystemTime> =
                rat_q_at.iter().map(|&ms| ms_to_system_time(ms)).collect();
            let global_min_from = ms_to_system_time(rat_q_fast_from.iter().copied().min().unwrap());
            let global_max_at = ms_to_system_time(rat_q_at.iter().copied().max().unwrap());
            let rows = tx
                .query(
                    SQL_PLACE_POINTS_RATIO_FAST,
                    &[
                        &rat_q_idx,
                        &rat_q_dev,
                        &rat_q_num,
                        &rat_q_den,
                        &rat_q_fast_from_ts,
                        &rat_q_at_ts,
                        &global_min_from,
                        &global_max_at,
                    ],
                )
                .await?;
            let mut unaligned_num_ts: BTreeMap<i32, i64> = BTreeMap::new();
            for row in rows {
                let idx: i32 = row.get(0);
                let val: Option<f64> = row.get(1);
                let num_ts: i64 = row.get(2);
                if let Some(v) = val {
                    rat_answers.insert(idx, (v, num_ts));
                } else {
                    unaligned_num_ts.insert(idx, num_ts);
                }
            }

            let mut pending_by_key: BTreeMap<(i64, i64, i64), PendingGroup> = BTreeMap::new();
            for i in 0..rat_q_idx.len() {
                let idx = rat_q_idx[i];
                if rat_answers.contains_key(&idx) {
                    continue;
                }
                let (search_hi, init_chunk) = if let Some(&nts) = unaligned_num_ts.get(&idx) {
                    (nts, FAST_LOOKBACK_MS)
                } else {
                    (rat_q_fast_from[i], FALLBACK_CHUNK_MS)
                };
                if rat_q_vfrom[i] < search_hi {
                    let group = pending_by_key
                        .entry((rat_q_dev[i], rat_q_num[i], rat_q_den[i]))
                        .or_insert_with(|| PendingGroup {
                            probes: Vec::new(),
                            chunk_ms: init_chunk,
                        });
                    group.chunk_ms = group.chunk_ms.min(init_chunk);
                    group.probes.push(PendingProbe {
                        idx,
                        visit_from: rat_q_vfrom[i],
                        search_hi,
                    });
                }
            }

            resolve_pending_probes(&mut pending_by_key, &mut rat_answers, |keys, g_lo, g_hi| {
                let tx_ref = &tx;
                let g_idx: Vec<i32> = (0..keys.len())
                    .map(|p| i32::try_from(p).unwrap_or(i32::MAX))
                    .collect();
                let g_dev: Vec<i64> = keys.iter().map(|&(d, _, _)| d).collect();
                let g_num: Vec<i64> = keys.iter().map(|&(_, n, _)| n).collect();
                let g_den: Vec<i64> = keys.iter().map(|&(_, _, dn)| dn).collect();
                let g_lo_ts: Vec<std::time::SystemTime> =
                    g_lo.iter().map(|&ms| ms_to_system_time(ms)).collect();
                let g_hi_ts: Vec<std::time::SystemTime> =
                    g_hi.iter().map(|&ms| ms_to_system_time(ms)).collect();
                let g_min_lo = ms_to_system_time(g_lo.iter().copied().min().unwrap());
                let g_max_hi = ms_to_system_time(g_hi.iter().copied().max().unwrap());
                let g_lo_owned: Vec<i64> = g_lo.to_vec();
                let keys_owned: Vec<(i64, i64, i64)> = keys.to_vec();
                async move {
                    // First try the O(1) aligned two-LATERAL lookup on each chunk.
                    let rows = tx_ref
                        .query(
                            SQL_PLACE_POINTS_RATIO_FALLBACK_ALIGNED,
                            &[
                                &g_idx, &g_dev, &g_num, &g_den, &g_lo_ts, &g_hi_ts, &g_min_lo,
                                &g_max_hi,
                            ],
                        )
                        .await?;
                    let mut found_map: BTreeMap<usize, (f64, UnixMillis)> = BTreeMap::new();
                    let mut u_idx: Vec<i32> = Vec::new();
                    let mut u_dev: Vec<i64> = Vec::new();
                    let mut u_num: Vec<i64> = Vec::new();
                    let mut u_den: Vec<i64> = Vec::new();
                    let mut u_lo: Vec<i64> = Vec::new();
                    let mut u_hi: Vec<i64> = Vec::new();
                    for row in rows {
                        let pos = usize::try_from(row.get::<_, i32>(0)).map_err(corrupt)?;
                        let val: Option<f64> = row.get(1);
                        let num_ts: i64 = row.get(2);
                        if let Some(v) = val {
                            found_map.insert(pos, (v, num_ts));
                        } else if g_lo_owned[pos] < num_ts {
                            let (did, nmid, dmid) = keys_owned[pos];
                            u_idx.push(i32::try_from(pos).map_err(corrupt)?);
                            u_dev.push(did);
                            u_num.push(nmid);
                            u_den.push(dmid);
                            u_lo.push(g_lo_owned[pos]);
                            u_hi.push(num_ts);
                        }
                    }

                    // Only for keys whose newest numerator in this chunk had no valid
                    // denominator (orphan numerator or denominator <= 0), scan the
                    // bounded chunk [lo, num_ts) via pair join.
                    if !u_idx.is_empty() {
                        let u_lo_ts: Vec<std::time::SystemTime> =
                            u_lo.iter().map(|&ms| ms_to_system_time(ms)).collect();
                        let u_hi_ts: Vec<std::time::SystemTime> =
                            u_hi.iter().map(|&ms| ms_to_system_time(ms)).collect();
                        let u_min_lo = ms_to_system_time(u_lo.iter().copied().min().unwrap());
                        let u_max_hi = ms_to_system_time(u_hi.iter().copied().max().unwrap());
                        let join_rows = tx_ref
                            .query(
                                SQL_PLACE_POINTS_RATIO_FALLBACK_JOIN,
                                &[
                                    &u_idx, &u_dev, &u_num, &u_den, &u_lo_ts, &u_hi_ts, &u_min_lo,
                                    &u_max_hi,
                                ],
                            )
                            .await?;
                        for row in join_rows {
                            let pos = usize::try_from(row.get::<_, i32>(0)).map_err(corrupt)?;
                            found_map.insert(pos, (row.get(1), row.get(2)));
                        }
                    }
                    Ok(found_map)
                }
            })
            .await?;
        }

        tx.commit().await?;

        // Assemble moments in exact requested order.
        let mut moments = Vec::with_capacity(query.at.len());
        for (m_idx, &at) in query.at.iter().enumerate() {
            let mut m_devices = Vec::with_capacity(candidates.len());
            for (d_idx, cand) in candidates.iter().enumerate() {
                let membership = cand.memberships[m_idx];
                let (inside, visit) = match membership {
                    MomentMembership::Inside(v) => (Some(true), Some(v)),
                    MomentMembership::Outside => (Some(false), None),
                    MomentMembership::Unknown => (None, None),
                };

                let mut readings = Vec::new();

                // Capabilities
                for (req_idx, req_cap) in cap_strings.iter().enumerate() {
                    let supp = &dev_cap_support[d_idx][req_idx];
                    if matches!(supp, CapSupport::Forbidden) {
                        continue;
                    }
                    match membership {
                        MomentMembership::Outside => {
                            readings.push(PointReading {
                                kind: TelemetrySeriesKind::Capability,
                                endpoint: None,
                                capability: req_cap.clone(),
                                unit: None,
                                value: None,
                                sample_at: None,
                                age_ms: None,
                                fresh: false,
                                reason: PointReadingReason::Outside,
                            });
                        }
                        MomentMembership::Unknown => {
                            readings.push(PointReading {
                                kind: TelemetrySeriesKind::Capability,
                                endpoint: None,
                                capability: req_cap.clone(),
                                unit: None,
                                value: None,
                                sample_at: None,
                                age_ms: None,
                                fresh: false,
                                reason: PointReadingReason::Unknown,
                            });
                        }
                        MomentMembership::Inside(_) => match supp {
                            CapSupport::Forbidden => unreachable!(),
                            CapSupport::Unsupported => {
                                readings.push(PointReading {
                                    kind: TelemetrySeriesKind::Capability,
                                    endpoint: None,
                                    capability: req_cap.clone(),
                                    unit: None,
                                    value: None,
                                    sample_at: None,
                                    age_ms: None,
                                    fresh: false,
                                    reason: PointReadingReason::Unsupported,
                                });
                            }
                            CapSupport::Supported(eps) => {
                                for (ep_idx, (ep, _, unit, _)) in eps.iter().enumerate() {
                                    let ans = cap_probe_key
                                        .get(&(m_idx, d_idx, req_idx, ep_idx))
                                        .and_then(|qid| cap_answers.get(qid).copied());
                                    if let Some((val, sample_at)) = ans {
                                        let age_ms = at - sample_at;
                                        readings.push(PointReading {
                                            kind: TelemetrySeriesKind::Capability,
                                            endpoint: Some(*ep),
                                            capability: req_cap.clone(),
                                            unit: unit.clone(),
                                            value: Some(val),
                                            sample_at: Some(sample_at),
                                            age_ms: Some(age_ms),
                                            fresh: age_ms <= query.max_age_ms,
                                            reason: PointReadingReason::Ok,
                                        });
                                    } else {
                                        readings.push(PointReading {
                                            kind: TelemetrySeriesKind::Capability,
                                            endpoint: Some(*ep),
                                            capability: req_cap.clone(),
                                            unit: unit.clone(),
                                            value: None,
                                            sample_at: None,
                                            age_ms: None,
                                            fresh: false,
                                            reason: PointReadingReason::Missing,
                                        });
                                    }
                                }
                            }
                        },
                    }
                }

                // Ratios
                for (req_idx, (_, _, label)) in ratio_pairs.iter().enumerate() {
                    let supp = &dev_rat_support[d_idx][req_idx];
                    if matches!(supp, RatioSupport::Forbidden) {
                        continue;
                    }
                    match membership {
                        MomentMembership::Outside => {
                            readings.push(PointReading {
                                kind: TelemetrySeriesKind::Ratio,
                                endpoint: None,
                                capability: label.clone(),
                                unit: None,
                                value: None,
                                sample_at: None,
                                age_ms: None,
                                fresh: false,
                                reason: PointReadingReason::Outside,
                            });
                        }
                        MomentMembership::Unknown => {
                            readings.push(PointReading {
                                kind: TelemetrySeriesKind::Ratio,
                                endpoint: None,
                                capability: label.clone(),
                                unit: None,
                                value: None,
                                sample_at: None,
                                age_ms: None,
                                fresh: false,
                                reason: PointReadingReason::Unknown,
                            });
                        }
                        MomentMembership::Inside(_) => match supp {
                            RatioSupport::Forbidden => unreachable!(),
                            RatioSupport::Unsupported => {
                                readings.push(PointReading {
                                    kind: TelemetrySeriesKind::Ratio,
                                    endpoint: None,
                                    capability: label.clone(),
                                    unit: None,
                                    value: None,
                                    sample_at: None,
                                    age_ms: None,
                                    fresh: false,
                                    reason: PointReadingReason::Unsupported,
                                });
                            }
                            RatioSupport::Supported(eps) => {
                                for (ep_idx, &(ep, _, _, _)) in eps.iter().enumerate() {
                                    let ans = rat_probe_key
                                        .get(&(m_idx, d_idx, req_idx, ep_idx))
                                        .and_then(|qid| rat_answers.get(qid).copied());
                                    if let Some((val, sample_at)) = ans {
                                        let age_ms = at - sample_at;
                                        readings.push(PointReading {
                                            kind: TelemetrySeriesKind::Ratio,
                                            endpoint: Some(ep),
                                            capability: label.clone(),
                                            unit: None,
                                            value: Some(val),
                                            sample_at: Some(sample_at),
                                            age_ms: Some(age_ms),
                                            fresh: age_ms <= query.max_age_ms,
                                            reason: PointReadingReason::Ok,
                                        });
                                    } else {
                                        readings.push(PointReading {
                                            kind: TelemetrySeriesKind::Ratio,
                                            endpoint: Some(ep),
                                            capability: label.clone(),
                                            unit: None,
                                            value: None,
                                            sample_at: None,
                                            age_ms: None,
                                            fresh: false,
                                            reason: PointReadingReason::Missing,
                                        });
                                    }
                                }
                            }
                        },
                    }
                }

                m_devices.push(PointMomentDevice {
                    device: cand.meta.id,
                    retired: cand.meta.retired,
                    inside,
                    visit,
                    readings,
                });
            }
            moments.push(PointMoment {
                at,
                devices: m_devices,
            });
        }

        Ok(PlacePointsResult {
            place: query.place.canonical_string(),
            max_age_ms: query.max_age_ms,
            moments,
            next_after_device,
        })
    }

    /// C3: Count reported samples in `[from, to)` and find lifetime `first_at`/`last_at`
    /// for each requested `SeriesId` of `device` (only for `reported` capabilities).
    pub async fn device_measurement_stats(
        &self,
        device: DeviceId,
        series: &[SeriesId],
        from: UnixMillis,
        to: UnixMillis,
    ) -> Result<Vec<MeasurementStats>, LocationStoreError> {
        if series.is_empty() {
            return Ok(Vec::new());
        }
        let metrics: Vec<i64> = series.iter().map(|s| s.0).collect();
        let from_ts = ms_to_system_time(from);
        let to_ts = ms_to_system_time(to);
        let recent_floor_ts = ms_to_system_time(to.saturating_sub(FAST_LOOKBACK_MS));
        let client = self.app.get().await?;
        let rows = client
            .query(
                "SELECT m.metric_id,
                        (SELECT (extract(epoch FROM t.ts) * 1000)::bigint
                         FROM telemetry.telemetry t
                         WHERE t.device_id = $1 AND t.metric_id = m.metric_id
                         ORDER BY t.ts ASC LIMIT 1) AS first_at,
                        (SELECT (extract(epoch FROM t.ts) * 1000)::bigint
                         FROM telemetry.telemetry t
                         WHERE t.device_id = $1
                           AND t.metric_id = m.metric_id
                           AND t.ts >= $5
                         ORDER BY t.ts DESC LIMIT 1) AS recent_last_at,
                        (SELECT count(*)
                         FROM telemetry.telemetry t
                         WHERE t.device_id = $1 AND t.metric_id = m.metric_id
                           AND t.ts >= $3
                           AND t.ts <  $4) AS samples
                 FROM unnest($2::int8[]) AS m(metric_id)",
                &[&device.0, &metrics, &from_ts, &to_ts, &recent_floor_ts],
            )
            .await?;

        let mut stats: Vec<MeasurementStats> = rows
            .into_iter()
            .map(|r| MeasurementStats {
                series: SeriesId(r.get(0)),
                first_at: r.get(1),
                last_at: r.get(2),
                samples: r.get(3),
            })
            .collect();

        // Only for series that had at least one lifetime sample (`first_at.is_some()`) but no
        // sample since `to - 48h`, fall back to scanning `< recent_floor_ts` for `last_at`.
        let stale_metrics: Vec<i64> = stats
            .iter()
            .filter(|s| s.first_at.is_some() && s.last_at.is_none())
            .map(|s| s.series.0)
            .collect();
        if !stale_metrics.is_empty() {
            let fallback_rows = client
                .query(
                    "SELECT m.metric_id,
                            (SELECT (extract(epoch FROM t.ts) * 1000)::bigint
                             FROM telemetry.telemetry t
                             WHERE t.device_id = $1
                               AND t.metric_id = m.metric_id
                               AND t.ts < $3
                             ORDER BY t.ts DESC LIMIT 1) AS last_at
                     FROM unnest($2::int8[]) AS m(metric_id)",
                    &[&device.0, &stale_metrics, &recent_floor_ts],
                )
                .await?;
            let fallback_map: BTreeMap<i64, Option<UnixMillis>> = fallback_rows
                .into_iter()
                .map(|r| (r.get(0), r.get(1)))
                .collect();
            for s in &mut stats {
                if s.last_at.is_none()
                    && let Some(&found) = fallback_map.get(&s.series.0)
                {
                    s.last_at = found;
                }
            }
        }

        Ok(stats)
    }

    /// Read the newest `limit` location audit events, newest sequence first.
    pub async fn location_audit(
        &self,
        limit: u32,
    ) -> Result<Vec<LocationAuditEvent>, LocationStoreError> {
        let page = self
            .location_audit_filtered(&LocationAuditQuery {
                limit,
                place: None,
                before: None,
                after: None,
            })
            .await?;
        Ok(page.events)
    }

    /// C5: Filtered, cursor-paginated location audit read (filters applied before `limit`).
    pub async fn location_audit_filtered(
        &self,
        query: &LocationAuditQuery,
    ) -> Result<LocationAuditPage, LocationStoreError> {
        let mut client = self.app.get().await?;
        let tx = client
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await?;

        if let Some(pf) = query.place {
            let catalog = load_catalog_tx(&tx).await?;
            validate_place_exists(&catalog, pf, None)?;
        }

        let fetch_limit = i64::from(query.limit) + 1;
        let rows = match query.place {
            None => {
                tx.query(
                    "SELECT seq, (extract(epoch FROM at) * 1000)::bigint, principal, outcome, op,
                            revision, target_kind, target_id,
                            before_snapshot::text, after_snapshot::text, reason
                     FROM app.location_audit
                     WHERE ($1::bigint IS NULL OR seq < $1)
                       AND ($2::bigint IS NULL OR seq > $2)
                     ORDER BY seq DESC
                     LIMIT $3",
                    &[&query.before, &query.after, &fetch_limit],
                )
                .await?
            }
            Some(PlaceFilter::Site(sid)) => {
                tx.query(
                    "SELECT seq, (extract(epoch FROM at) * 1000)::bigint, principal, outcome, op,
                            revision, target_kind, target_id,
                            before_snapshot::text, after_snapshot::text, reason
                     FROM app.location_audit
                     WHERE outcome = 'changed'
                       AND (
                           (target_kind = 'site' AND target_id = $4)
                           OR (before_snapshot -> 'site' ->> 'id')::bigint = $4
                           OR (after_snapshot -> 'site' ->> 'id')::bigint = $4
                       )
                       AND ($1::bigint IS NULL OR seq < $1)
                       AND ($2::bigint IS NULL OR seq > $2)
                     ORDER BY seq DESC
                     LIMIT $3",
                    &[&query.before, &query.after, &fetch_limit, &sid.0],
                )
                .await?
            }
            Some(PlaceFilter::Room(sid, rid)) => {
                tx.query(
                    "SELECT seq, (extract(epoch FROM at) * 1000)::bigint, principal, outcome, op,
                            revision, target_kind, target_id,
                            before_snapshot::text, after_snapshot::text, reason
                     FROM app.location_audit
                     WHERE outcome = 'changed'
                       AND (
                           (target_kind = 'room' AND target_id = $5
                            AND ((before_snapshot -> 'site' ->> 'id')::bigint = $4
                                 OR (after_snapshot -> 'site' ->> 'id')::bigint = $4))
                           OR ((before_snapshot -> 'site' ->> 'id')::bigint = $4
                               AND (before_snapshot -> 'room' ->> 'id')::bigint = $5)
                           OR ((after_snapshot -> 'site' ->> 'id')::bigint = $4
                               AND (after_snapshot -> 'room' ->> 'id')::bigint = $5)
                       )
                       AND ($1::bigint IS NULL OR seq < $1)
                       AND ($2::bigint IS NULL OR seq > $2)
                     ORDER BY seq DESC
                     LIMIT $3",
                    &[&query.before, &query.after, &fetch_limit, &sid.0, &rid.0],
                )
                .await?
            }
            Some(PlaceFilter::Direct(sid)) => {
                tx.query(
                    "SELECT seq, (extract(epoch FROM at) * 1000)::bigint, principal, outcome, op,
                            revision, target_kind, target_id,
                            before_snapshot::text, after_snapshot::text, reason
                     FROM app.location_audit
                     WHERE outcome = 'changed'
                       AND op = 'place'
                       AND (
                           ((before_snapshot -> 'site' ->> 'id')::bigint = $4
                            AND (before_snapshot -> 'room' ->> 'id') IS NULL)
                           OR ((after_snapshot -> 'site' ->> 'id')::bigint = $4
                               AND (after_snapshot -> 'room' ->> 'id') IS NULL)
                       )
                       AND ($1::bigint IS NULL OR seq < $1)
                       AND ($2::bigint IS NULL OR seq > $2)
                     ORDER BY seq DESC
                     LIMIT $3",
                    &[&query.before, &query.after, &fetch_limit, &sid.0],
                )
                .await?
            }
            Some(PlaceFilter::Unassigned) => {
                tx.query(
                    "SELECT seq, (extract(epoch FROM at) * 1000)::bigint, principal, outcome, op,
                            revision, target_kind, target_id,
                            before_snapshot::text, after_snapshot::text, reason
                     FROM app.location_audit
                     WHERE outcome = 'changed'
                       AND op = 'place'
                       AND (
                           (before_snapshot -> 'site' ->> 'id') IS NULL
                           OR (after_snapshot -> 'site' ->> 'id') IS NULL
                       )
                       AND ($1::bigint IS NULL OR seq < $1)
                       AND ($2::bigint IS NULL OR seq > $2)
                     ORDER BY seq DESC
                     LIMIT $3",
                    &[&query.before, &query.after, &fetch_limit],
                )
                .await?
            }
        };

        tx.commit().await?;

        let has_more = rows.len() > query.limit as usize;
        let take = if has_more {
            query.limit as usize
        } else {
            rows.len()
        };
        let mut events = Vec::with_capacity(take);
        for row in rows.iter().take(take) {
            events.push(parse_audit_row(row)?);
        }
        let next_before = if has_more {
            events.last().map(|e| e.seq)
        } else {
            None
        };
        Ok(LocationAuditPage {
            events,
            next_before,
        })
    }

    /// Record one authenticated 403 denial on `POST /api/v1/locations` or
    /// `GET /api/v1/locations/audit` in its own transaction. Never advances revision.
    pub async fn log_location_denial(
        &self,
        principal: &Principal,
        op: LocationDenialOp,
    ) -> Result<(), LocationStoreError> {
        self.app
            .get()
            .await?
            .execute(
                "INSERT INTO app.location_audit
                     (principal, outcome, op, revision, target_kind, target_id,
                      before_snapshot, after_snapshot, reason)
                 VALUES ($1, 'denied', $2, NULL, NULL, NULL, NULL, NULL, 'forbidden')",
                &[&principal_text(principal), &op.as_str()],
            )
            .await?;
        Ok(())
    }

    /// Consistency check used by storage tests to verify placement history invariants
    /// (no overlapping intervals, open interval matches `app.devices`, strictly increasing
    /// boundaries, removal coverage, no overlap with `app.placement_unknown`).
    /// Returns an empty vector when all invariants hold.
    pub async fn check_placement_consistency(&self) -> Result<Vec<String>, LocationStoreError> {
        let client = self.app.get().await?;
        let mut problems = Vec::new();

        // 1. Overlapping placement intervals for the same device.
        let overlaps: i64 = client
            .query_one(
                "SELECT count(*)
                 FROM app.device_placements a
                 JOIN app.device_placements b
                   ON a.device_id = b.device_id
                  AND a.id < b.id
                  AND a.from_at < COALESCE(b.to_at, 'infinity'::timestamptz)
                  AND b.from_at < COALESCE(a.to_at, 'infinity'::timestamptz)",
                &[],
            )
            .await?
            .get(0);
        if overlaps > 0 {
            problems.push(format!(
                "found {overlaps} overlapping placement interval pairs"
            ));
        }

        // 2. Open placement vs app.devices (site_id, room_id, lifecycle).
        let open_mismatches = client
            .query(
                "SELECT d.id, d.lifecycle, d.site_id, d.room_id,
                        p.site_id, p.room_id, p.id
                 FROM app.devices d
                 LEFT JOIN app.device_placements p
                   ON p.device_id = d.id AND p.to_at IS NULL
                 WHERE (d.lifecycle = 'removed' AND p.id IS NOT NULL)
                    OR (d.lifecycle <> 'removed' AND d.site_id IS NULL AND p.id IS NOT NULL)
                    OR (d.lifecycle <> 'removed' AND d.site_id IS NOT NULL AND (
                           p.id IS NULL
                           OR p.site_id IS DISTINCT FROM d.site_id
                           OR p.room_id IS DISTINCT FROM d.room_id
                       ))",
                &[],
            )
            .await?;
        for row in open_mismatches {
            let did: i64 = row.get(0);
            problems.push(format!("open placement mismatch on device {did}"));
        }

        // 3. Placement intervals overlapping persisted unknown gaps.
        let unknown_overlaps: i64 = client
            .query_one(
                "SELECT count(*)
                 FROM app.device_placements p
                 JOIN app.placement_unknown u
                   ON u.device_id = p.device_id
                  AND p.from_at < u.to_at
                  AND u.from_at < COALESCE(p.to_at, 'infinity'::timestamptz)",
                &[],
            )
            .await?
            .get(0);
        if unknown_overlaps > 0 {
            problems.push(format!(
                "found {unknown_overlaps} placement/unknown overlap pairs"
            ));
        }

        // 4. Removed devices missing a device_removals row or having intervals past removed_at.
        let missing_removals: i64 = client
            .query_one(
                "SELECT count(*)
                 FROM app.devices d
                 LEFT JOIN app.device_removals r ON r.device_id = d.id
                 WHERE d.lifecycle = 'removed' AND r.device_id IS NULL",
                &[],
            )
            .await?
            .get(0);
        if missing_removals > 0 {
            problems.push(format!(
                "found {missing_removals} removed devices without device_removals rows"
            ));
        }

        let past_removal: i64 = client
            .query_one(
                "SELECT count(*)
                 FROM app.device_placements p
                 JOIN app.device_removals r ON r.device_id = p.device_id
                 WHERE r.removed_at IS NOT NULL
                   AND (p.to_at IS NULL OR p.to_at > r.removed_at)",
                &[],
            )
            .await?
            .get(0);
        if past_removal > 0 {
            problems.push(format!(
                "found {past_removal} intervals extending past device removal"
            ));
        }

        // 5. Overlapping persisted unknown gaps for the same device.
        let unk_self_overlaps: i64 = client
            .query_one(
                "SELECT count(*)
                 FROM app.placement_unknown a
                 JOIN app.placement_unknown b
                   ON a.device_id = b.device_id
                  AND a.from_at < b.from_at
                  AND b.from_at < a.to_at",
                &[],
            )
            .await?
            .get(0);
        if unk_self_overlaps > 0 {
            problems.push(format!(
                "found {unk_self_overlaps} overlapping placement_unknown rows"
            ));
        }

        // 6. Revision ordering within each device's intervals:
        //    - when both from_revision and to_revision are present, to_revision > from_revision
        //    - across consecutive intervals ordered by from_at, revisions must be non-decreasing
        //      (from_revision strictly increasing when both present, and prev.to_revision <= next.from_revision)
        let bad_rev_within: i64 = client
            .query_one(
                "SELECT count(*)
                 FROM app.device_placements
                 WHERE from_revision IS NOT NULL
                   AND to_revision IS NOT NULL
                   AND to_revision <= from_revision",
                &[],
            )
            .await?
            .get(0);
        if bad_rev_within > 0 {
            problems.push(format!(
                "found {bad_rev_within} placement intervals with to_revision <= from_revision"
            ));
        }

        let bad_rev_order: i64 = client
            .query_one(
                "WITH ordered AS (
                     SELECT device_id,
                            from_revision,
                            to_revision,
                            LAG(from_revision) OVER (PARTITION BY device_id ORDER BY from_at) AS prev_from_rev,
                            LAG(to_revision) OVER (PARTITION BY device_id ORDER BY from_at) AS prev_to_rev
                     FROM app.device_placements
                 )
                 SELECT count(*)
                 FROM ordered
                 WHERE (prev_from_rev IS NOT NULL AND from_revision IS NOT NULL AND from_revision <= prev_from_rev)
                    OR (prev_to_rev IS NOT NULL AND from_revision IS NOT NULL AND from_revision < prev_to_rev)",
                &[],
            )
            .await?
            .get(0);
        if bad_rev_order > 0 {
            problems.push(format!(
                "found {bad_rev_order} placement intervals with out-of-order revisions"
            ));
        }

        Ok(problems)
    }

    /// Shared helper called inside `Store::retire` after locking plugin and
    /// revision rows. Clears `site_id`/`room_id` on the same UPDATE that sets
    /// `removed`, closes open placement intervals, writes `app.device_removals`
    /// for every retired device (placed or unassigned), and emits one `place`
    /// (`reason = "retired"`) event per actually placed device in ascending ID order.
    pub(crate) async fn retire_locations_in_tx(
        tx: &tokio_postgres::Transaction<'_>,
        instance: &str,
        actor: &Principal,
    ) -> Result<(), StoreError> {
        Self::retire_locations_in_tx_at(tx, instance, actor, PlacementClock::System).await
    }

    pub(crate) async fn retire_locations_in_tx_at(
        tx: &tokio_postgres::Transaction<'_>,
        instance: &str,
        actor: &Principal,
        clock: PlacementClock,
    ) -> Result<(), StoreError> {
        // Lock singleton revision row BEFORE affected device rows.
        let mut revision: i64 = tx
            .query_one(
                "SELECT revision FROM app.location_revision WHERE singleton = 1 FOR UPDATE",
                &[],
            )
            .await?
            .get(0);

        // Lock affected device rows in ascending ID order and read current names.
        let rows = tx
            .query(
                "SELECT d.id, d.lifecycle, d.site_id, s.name, d.room_id, r.name
                 FROM app.devices d
                 LEFT JOIN app.sites s ON s.id = d.site_id
                 LEFT JOIN app.rooms r ON r.id = d.room_id
                 WHERE d.plugin_id = $1
                 ORDER BY d.id
                 FOR UPDATE OF d",
                &[&instance],
            )
            .await?;

        let retiring_ids: Vec<i64> = rows
            .iter()
            .filter(|r| r.get::<_, &str>(1) != "removed")
            .map(|r| r.get::<_, i64>(0))
            .collect();

        let eff_at = compute_effective_instant(tx, &retiring_ids, clock).await?;

        // Clear both placement columns in the same UPDATE that marks removed.
        tx.execute(
            "UPDATE app.devices
             SET lifecycle = 'removed', site_id = NULL, room_id = NULL
             WHERE plugin_id = $1",
            &[&instance],
        )
        .await?;

        let unassigned = LocationAuditSnapshot {
            site: None,
            room: None,
        };
        let mut bumped = false;
        for row in rows {
            let device_id: i64 = row.get(0);
            let already_removed = row.get::<_, &str>(1) == "removed";
            if !already_removed {
                tx.execute(
                    "INSERT INTO app.device_removals (device_id, removed_at, provenance)
                     VALUES ($1, timestamptz 'epoch' + ($2::bigint * interval '1 millisecond'), 'recorded')
                     ON CONFLICT (device_id) DO NOTHING",
                    &[&device_id, &eff_at],
                )
                .await?;
            }

            let Some(site_id) = row.get::<_, Option<i64>>(2) else {
                continue;
            };
            let site_name: String = row
                .get::<_, Option<String>>(3)
                .ok_or_else(|| corrupt(format!("missing site {site_id} during retire")))?;
            let room = match (
                row.get::<_, Option<i64>>(4),
                row.get::<_, Option<String>>(5),
            ) {
                (Some(rid), Some(rname)) => Some(LocationAuditRef {
                    id: rid,
                    name: rname,
                }),
                (None, None) => None,
                _ => return Err(corrupt(format!("inconsistent room on device {device_id}"))),
            };
            let before = LocationAuditSnapshot {
                site: Some(LocationAuditRef {
                    id: site_id,
                    name: site_name,
                }),
                room,
            };
            if revision >= MAX_SAFE_INT {
                return Err(corrupt("location revision overflow during retire"));
            }
            revision += 1;
            bumped = true;
            write_placement_interval(
                tx,
                DeviceId(device_id),
                Placement::Unassigned,
                eff_at,
                revision,
            )
            .await?;
            insert_success_audit(
                tx,
                &SuccessAuditRow {
                    at: Some(eff_at),
                    principal: actor,
                    op: "place",
                    revision,
                    target_kind: "device",
                    target_id: device_id,
                    before: Some(&before),
                    after: Some(&unassigned),
                    reason: Some("retired"),
                },
            )
            .await?;
        }
        if bumped {
            tx.execute(
                "UPDATE app.location_revision SET revision = $1 WHERE singleton = 1",
                &[&revision],
            )
            .await?;
        }
        Ok(())
    }
}
