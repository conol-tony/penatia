//! PostgreSQL persistence for sites, rooms, device placements and location audit.

use std::collections::BTreeMap;

use penatia_core::locations::{
    Catalog, LocationChange, LocationDelta, LocationError, LocationName, MAX_SAFE_INT, Placement,
    PlanOutcome, Room, RoomId, Site, SiteId, plan_change,
};
use penatia_core::model::{DeviceId, Principal, UnixMillis};
use serde::{Deserialize, Serialize};
use tokio_postgres::IsolationLevel;

use crate::{Store, StoreError, corrupt, principal_text};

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
    Ok(())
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
                let site_col = after.site_id().map(|s| s.0);
                let room_col = after.room_id().map(|r| r.0);
                tx.execute(
                    "UPDATE app.devices SET site_id = $2, room_id = $3 WHERE id = $1",
                    &[&device_id.0, &site_col, &room_col],
                )
                .await?;
                (
                    "place",
                    "device",
                    device_id.0,
                    Some(placement_snapshot(&catalog, before)?),
                    Some(placement_snapshot(&catalog, after)?),
                )
            }
        };

        tx.execute(
            "UPDATE app.location_revision SET revision = $1 WHERE singleton = 1",
            &[&next_revision],
        )
        .await?;
        insert_success_audit(
            &tx,
            &SuccessAuditRow {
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

    /// Read the newest `limit` location audit events, newest sequence first.
    pub async fn location_audit(
        &self,
        limit: u32,
    ) -> Result<Vec<LocationAuditEvent>, LocationStoreError> {
        let rows = self
            .app
            .get()
            .await?
            .query(
                "SELECT seq, (extract(epoch FROM at) * 1000)::bigint, principal, outcome, op,
                        revision, target_kind, target_id,
                        before_snapshot::text, after_snapshot::text, reason
                 FROM app.location_audit
                 ORDER BY seq DESC
                 LIMIT $1",
                &[&i64::from(limit)],
            )
            .await?;
        let mut events = Vec::with_capacity(rows.len());
        for row in rows {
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
            events.push(LocationAuditEvent {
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
            });
        }
        Ok(events)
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

    /// Shared helper called inside `Store::retire` after locking plugin and
    /// revision rows. Clears `site_id`/`room_id` on the same UPDATE that sets
    /// `removed`, and emits one `place` (`reason = "retired"`) event per
    /// actually placed device in ascending ID order.
    pub(crate) async fn retire_locations_in_tx(
        tx: &tokio_postgres::Transaction<'_>,
        instance: &str,
        actor: &Principal,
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
                "SELECT d.id, d.site_id, s.name, d.room_id, r.name
                 FROM app.devices d
                 LEFT JOIN app.sites s ON s.id = d.site_id
                 LEFT JOIN app.rooms r ON r.id = d.room_id
                 WHERE d.plugin_id = $1
                 ORDER BY d.id
                 FOR UPDATE OF d",
                &[&instance],
            )
            .await?;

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
            let Some(site_id) = row.get::<_, Option<i64>>(1) else {
                continue;
            };
            let site_name: String = row
                .get::<_, Option<String>>(2)
                .ok_or_else(|| corrupt(format!("missing site {site_id} during retire")))?;
            let room = match (
                row.get::<_, Option<i64>>(3),
                row.get::<_, Option<String>>(4),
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
            insert_success_audit(
                tx,
                &SuccessAuditRow {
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
