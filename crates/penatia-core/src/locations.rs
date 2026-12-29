//! Physical locations: sites, rooms and device placement (Penatia #3).
//!
//! Pure domain types and validation only. Core performs no I/O and owns no
//! second long-lived catalog; storage supplies new IDs on insert and loads a
//! fresh [`Catalog`] inside its transaction before calling [`plan_change`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::model::DeviceId;

/// Maximum number of sites per gateway.
pub const MAX_SITES: usize = 32;
/// Maximum number of rooms per site.
pub const MAX_ROOMS_PER_SITE: usize = 64;
/// Maximum Unicode scalar count of a canonical location name.
pub const MAX_NAME_SCALARS: usize = 64;
/// Maximum JSON safe integer (`2^53 - 1`).
pub const MAX_SAFE_INT: i64 = 9_007_199_254_740_991;
/// Maximum number of placements in one `place_many` batch.
pub const MAX_PLACE_MANY: usize = 64;

/// A site's database identity (`app.sites.id`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SiteId(pub i64);

impl SiteId {
    pub fn new(id: i64) -> Option<Self> {
        (1..=MAX_SAFE_INT).contains(&id).then_some(Self(id))
    }
}

/// A room's database identity (`app.rooms.id`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RoomId(pub i64);

impl RoomId {
    pub fn new(id: i64) -> Option<Self> {
        (1..=MAX_SAFE_INT).contains(&id).then_some(Self(id))
    }
}

/// Returns `true` when `c` is forbidden in a location name.
///
/// Rejects C0/C1 controls, DEL, bidi controls, every Unicode whitespace
/// character other than ordinary space `U+0020`, and the invisible characters
/// `U+00AD`, `U+200B`, `U+2060`, `U+FEFF`. Preserves `U+200C` (ZWNJ) and
/// `U+200D` (ZWJ) for scripts and emoji.
#[must_use]
pub fn is_forbidden_char(c: char) -> bool {
    matches!(
        c,
        '\u{0000}'..='\u{001F}'
            | '\u{007F}'..='\u{009F}'
            | '\u{00A0}'
            | '\u{00AD}'
            | '\u{061C}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{200B}'
            | '\u{200E}'..='\u{200F}'
            | '\u{2028}'..='\u{2029}'
            | '\u{202A}'..='\u{202E}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{2060}'
            | '\u{2066}'..='\u{2069}'
            | '\u{3000}'
            | '\u{FEFF}'
    ) || (c.is_whitespace() && c != ' ')
}

/// Fold only ASCII `A..=Z` to `a..=z`. All other Unicode scalars are preserved
/// verbatim with no locale-dependent folding or additional normalization.
#[must_use]
pub fn ascii_fold_key(name: &str) -> String {
    name.chars().map(|c| c.to_ascii_lowercase()).collect()
}

/// A validated, canonicalized site or room display name.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct LocationName(String);

impl LocationName {
    /// Validate and canonicalize `raw`:
    /// - Rejects any forbidden character before trimming.
    /// - Trims leading/trailing ordinary spaces (`U+0020`) and collapses runs
    ///   of ordinary spaces to one.
    /// - Requires `1..=64` Unicode scalar values after normalization.
    pub fn parse(raw: &str) -> Result<Self, LocationError> {
        if raw.chars().any(is_forbidden_char) {
            return Err(LocationError::InvalidName);
        }
        let mut normalized = String::with_capacity(raw.len());
        let mut prev_space = false;
        for c in raw.trim_matches(' ').chars() {
            if c == ' ' {
                if !prev_space {
                    normalized.push(' ');
                    prev_space = true;
                }
            } else {
                normalized.push(c);
                prev_space = false;
            }
        }
        let len = normalized.chars().count();
        if len == 0 || len > MAX_NAME_SCALARS {
            return Err(LocationError::InvalidName);
        }
        Ok(Self(normalized))
    }

    /// Construct from a value already stored in PostgreSQL, verifying it still
    /// matches canonical form.
    pub fn from_canonical(canonical: String) -> Result<Self, LocationError> {
        let parsed = Self::parse(&canonical)?;
        if parsed.0 != canonical {
            return Err(LocationError::InvalidName);
        }
        Ok(parsed)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Uniqueness key: ASCII `A..=Z` folded to `a..=z`, all other scalars exact.
    #[must_use]
    pub fn key(&self) -> String {
        ascii_fold_key(&self.0)
    }

    #[must_use]
    pub fn into_string(self) -> String {
        self.0
    }
}

impl fmt::Display for LocationName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A physical site within a gateway.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Site {
    pub id: SiteId,
    pub name: LocationName,
}

/// A named area belonging permanently to one site.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Room {
    pub id: RoomId,
    pub site_id: SiteId,
    pub name: LocationName,
}

/// Current placement of a registered device.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Placement {
    Unassigned,
    Site(SiteId),
    Room(SiteId, RoomId),
}

impl Placement {
    #[must_use]
    pub const fn site_id(self) -> Option<SiteId> {
        match self {
            Self::Unassigned => None,
            Self::Site(s) | Self::Room(s, _) => Some(s),
        }
    }

    #[must_use]
    pub const fn room_id(self) -> Option<RoomId> {
        match self {
            Self::Unassigned | Self::Site(_) => None,
            Self::Room(_, r) => Some(r),
        }
    }

    pub fn from_columns(
        site_id: Option<SiteId>,
        room_id: Option<RoomId>,
    ) -> Result<Self, LocationError> {
        match (site_id, room_id) {
            (None, None) => Ok(Self::Unassigned),
            (Some(s), None) => Ok(Self::Site(s)),
            (Some(s), Some(r)) => Ok(Self::Room(s, r)),
            (None, Some(_)) => Err(LocationError::RoomNotInSite),
        }
    }
}

/// Point-in-time snapshot of all sites, rooms and durable non-removed device placements.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Catalog {
    pub sites: BTreeMap<SiteId, Site>,
    pub rooms: BTreeMap<RoomId, Room>,
    pub placements: BTreeMap<DeviceId, Placement>,
}

/// Filtered snapshot returned to an authorized reader (`can_manage: false`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilteredCatalog {
    pub sites: Vec<Site>,
    pub rooms: Vec<Room>,
    pub placements: Vec<(DeviceId, Placement)>,
}

impl Catalog {
    /// Project for an admin caller: all sites, all rooms, and durable placements
    /// intersected with `visible_devices`, all sorted by ascending ID.
    #[must_use]
    pub fn admin_view(&self, visible_devices: &BTreeSet<DeviceId>) -> FilteredCatalog {
        let placements = self
            .placements
            .iter()
            .filter(|(id, _)| visible_devices.contains(id))
            .map(|(id, p)| (*id, *p))
            .collect();
        FilteredCatalog {
            sites: self.sites.values().cloned().collect(),
            rooms: self.rooms.values().cloned().collect(),
            placements,
        }
    }

    /// Project for a non-admin permitted reader: visible durable placements and
    /// exactly the parent closure of their referenced sites and rooms, sorted by
    /// ascending ID.
    #[must_use]
    pub fn reader_view(&self, visible_devices: &BTreeSet<DeviceId>) -> FilteredCatalog {
        let mut placements = Vec::new();
        let mut referenced_sites = BTreeSet::new();
        let mut referenced_rooms = BTreeSet::new();
        for (id, placement) in &self.placements {
            if !visible_devices.contains(id) {
                continue;
            }
            placements.push((*id, *placement));
            match *placement {
                Placement::Unassigned => {}
                Placement::Site(s) => {
                    referenced_sites.insert(s);
                }
                Placement::Room(s, r) => {
                    referenced_sites.insert(s);
                    referenced_rooms.insert(r);
                }
            }
        }
        let sites = referenced_sites
            .into_iter()
            .filter_map(|id| self.sites.get(&id).cloned())
            .collect();
        let rooms = referenced_rooms
            .into_iter()
            .filter_map(|id| self.rooms.get(&id).cloned())
            .collect();
        FilteredCatalog {
            sites,
            rooms,
            placements,
        }
    }
}

/// One device target inside [`LocationChange::PlaceMany`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaceEntry {
    pub device_id: DeviceId,
    pub site_id: Option<SiteId>,
    pub room_id: Option<RoomId>,
}

/// One validated placement change within a [`PlaceManyPlan`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaceDelta {
    pub device_id: DeviceId,
    pub before: Placement,
    pub after: Placement,
}

/// Validated outcome of [`plan_place_many`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaceManyPlan {
    /// Changed placements, ordered by ascending `device_id`.
    pub moved: Vec<PlaceDelta>,
    /// Unchanged device IDs, ordered by ascending `device_id`.
    pub unchanged: Vec<DeviceId>,
    /// First changed device ID (ascending), or the first request entry's device ID when unchanged.
    pub id: i64,
}

/// Location operations exposed by `POST /api/v1/locations`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocationChange {
    CreateSite {
        name: String,
    },
    RenameSite {
        site_id: SiteId,
        name: String,
    },
    DeleteSite {
        site_id: SiteId,
    },
    CreateRoom {
        site_id: SiteId,
        name: String,
    },
    RenameRoom {
        room_id: RoomId,
        name: String,
    },
    DeleteRoom {
        room_id: RoomId,
    },
    Place {
        device_id: DeviceId,
        site_id: Option<SiteId>,
        room_id: Option<RoomId>,
    },
    PlaceMany {
        placements: Vec<PlaceEntry>,
    },
}

/// Validated state transition produced by [`plan_change`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocationDelta {
    CreateSite {
        name: LocationName,
    },
    RenameSite {
        site_id: SiteId,
        before: LocationName,
        after: LocationName,
    },
    DeleteSite {
        site_id: SiteId,
        before: LocationName,
    },
    CreateRoom {
        site_id: SiteId,
        site_name: LocationName,
        name: LocationName,
    },
    RenameRoom {
        room_id: RoomId,
        site_id: SiteId,
        site_name: LocationName,
        before: LocationName,
        after: LocationName,
    },
    DeleteRoom {
        room_id: RoomId,
        site_id: SiteId,
        site_name: LocationName,
        before: LocationName,
    },
    Place {
        device_id: DeviceId,
        before: Placement,
        after: Placement,
    },
    PlaceMany(PlaceManyPlan),
}

/// Result of planning a location mutation against a [`Catalog`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanOutcome {
    /// Request matches current canonical state; apply no DML and emit no audit event.
    NoOp { id: i64 },
    /// Validated delta to persist, bump revision once, and audit once.
    Apply(LocationDelta),
}

/// Typed domain refusal returned by [`LocationName::parse`] and [`plan_change`].
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LocationError {
    #[error("name must be 1–64 valid characters after trimming spaces")]
    InvalidName,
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
    #[error("room does not belong to the specified site")]
    RoomNotInSite,
    #[error("{0}")]
    InvalidBatch(&'static str),
}

/// Validate `change` against `catalog` without performing I/O.
pub fn plan_change(
    catalog: &Catalog,
    change: &LocationChange,
) -> Result<PlanOutcome, LocationError> {
    match change {
        LocationChange::CreateSite { name } => {
            let name = LocationName::parse(name)?;
            let key = name.key();
            if catalog.sites.values().any(|site| site.name.key() == key) {
                return Err(LocationError::DuplicateName(
                    "a site with that name already exists",
                ));
            }
            if catalog.sites.len() >= MAX_SITES {
                return Err(LocationError::Limit("maximum number of sites reached (32)"));
            }
            Ok(PlanOutcome::Apply(LocationDelta::CreateSite { name }))
        }
        LocationChange::RenameSite { site_id, name } => {
            let site = catalog
                .sites
                .get(site_id)
                .ok_or(LocationError::NotFound("site not found"))?;
            let after = LocationName::parse(name)?;
            if site.name == after {
                return Ok(PlanOutcome::NoOp { id: site_id.0 });
            }
            let key = after.key();
            if catalog
                .sites
                .values()
                .any(|other| other.id != *site_id && other.name.key() == key)
            {
                return Err(LocationError::DuplicateName(
                    "a site with that name already exists",
                ));
            }
            Ok(PlanOutcome::Apply(LocationDelta::RenameSite {
                site_id: *site_id,
                before: site.name.clone(),
                after,
            }))
        }
        LocationChange::DeleteSite { site_id } => {
            let site = catalog
                .sites
                .get(site_id)
                .ok_or(LocationError::NotFound("site not found"))?;
            let room_count = catalog
                .rooms
                .values()
                .filter(|room| room.site_id == *site_id)
                .count();
            let device_count = catalog
                .placements
                .values()
                .filter(|placement| placement.site_id() == Some(*site_id))
                .count();
            if device_count > 0 || room_count > 0 {
                return Err(LocationError::NotEmpty {
                    device_count,
                    room_count,
                });
            }
            Ok(PlanOutcome::Apply(LocationDelta::DeleteSite {
                site_id: *site_id,
                before: site.name.clone(),
            }))
        }
        LocationChange::CreateRoom { site_id, name } => {
            let site = catalog
                .sites
                .get(site_id)
                .ok_or(LocationError::NotFound("site not found"))?;
            let name = LocationName::parse(name)?;
            let key = name.key();
            let siblings: Vec<&Room> = catalog
                .rooms
                .values()
                .filter(|room| room.site_id == *site_id)
                .collect();
            if siblings.iter().any(|room| room.name.key() == key) {
                return Err(LocationError::DuplicateName(
                    "a room with that name already exists in this site",
                ));
            }
            if siblings.len() >= MAX_ROOMS_PER_SITE {
                return Err(LocationError::Limit(
                    "maximum number of rooms reached for this site (64)",
                ));
            }
            Ok(PlanOutcome::Apply(LocationDelta::CreateRoom {
                site_id: *site_id,
                site_name: site.name.clone(),
                name,
            }))
        }
        LocationChange::RenameRoom { room_id, name } => {
            let room = catalog
                .rooms
                .get(room_id)
                .ok_or(LocationError::NotFound("room not found"))?;
            let site = catalog
                .sites
                .get(&room.site_id)
                .ok_or(LocationError::NotFound("site not found"))?;
            let after = LocationName::parse(name)?;
            if room.name == after {
                return Ok(PlanOutcome::NoOp { id: room_id.0 });
            }
            let key = after.key();
            if catalog.rooms.values().any(|other| {
                other.site_id == room.site_id && other.id != *room_id && other.name.key() == key
            }) {
                return Err(LocationError::DuplicateName(
                    "a room with that name already exists in this site",
                ));
            }
            Ok(PlanOutcome::Apply(LocationDelta::RenameRoom {
                room_id: *room_id,
                site_id: room.site_id,
                site_name: site.name.clone(),
                before: room.name.clone(),
                after,
            }))
        }
        LocationChange::DeleteRoom { room_id } => {
            let room = catalog
                .rooms
                .get(room_id)
                .ok_or(LocationError::NotFound("room not found"))?;
            let site = catalog
                .sites
                .get(&room.site_id)
                .ok_or(LocationError::NotFound("site not found"))?;
            let device_count = catalog
                .placements
                .values()
                .filter(|placement| placement.room_id() == Some(*room_id))
                .count();
            if device_count > 0 {
                return Err(LocationError::NotEmpty {
                    device_count,
                    room_count: 0,
                });
            }
            Ok(PlanOutcome::Apply(LocationDelta::DeleteRoom {
                room_id: *room_id,
                site_id: room.site_id,
                site_name: site.name.clone(),
                before: room.name.clone(),
            }))
        }
        LocationChange::Place {
            device_id,
            site_id,
            room_id,
        } => {
            let (before, after) = resolve_place_target(catalog, *device_id, *site_id, *room_id)?;
            if before == after {
                return Ok(PlanOutcome::NoOp { id: device_id.0 });
            }
            Ok(PlanOutcome::Apply(LocationDelta::Place {
                device_id: *device_id,
                before,
                after,
            }))
        }
        LocationChange::PlaceMany { placements } => {
            let plan = plan_place_many(catalog, placements)?;
            if plan.moved.is_empty() {
                return Ok(PlanOutcome::NoOp { id: plan.id });
            }
            Ok(PlanOutcome::Apply(LocationDelta::PlaceMany(plan)))
        }
    }
}

fn resolve_place_target(
    catalog: &Catalog,
    device_id: DeviceId,
    site_id: Option<SiteId>,
    room_id: Option<RoomId>,
) -> Result<(Placement, Placement), LocationError> {
    let before = *catalog
        .placements
        .get(&device_id)
        .ok_or(LocationError::NotFound("device not found"))?;
    let after = match (site_id, room_id) {
        (None, None) => Placement::Unassigned,
        (None, Some(_)) => return Err(LocationError::RoomNotInSite),
        (Some(sid), None) => {
            if !catalog.sites.contains_key(&sid) {
                return Err(LocationError::NotFound("site not found"));
            }
            Placement::Site(sid)
        }
        (Some(sid), Some(rid)) => {
            if !catalog.sites.contains_key(&sid) {
                return Err(LocationError::NotFound("site not found"));
            }
            let room = catalog
                .rooms
                .get(&rid)
                .ok_or(LocationError::NotFound("room not found"))?;
            if room.site_id != sid {
                return Err(LocationError::RoomNotInSite);
            }
            Placement::Room(sid, rid)
        }
    };
    Ok((before, after))
}

/// Validate a bulk `place_many` request against `catalog` without performing I/O.
///
/// Validates 1–64 entries with distinct `device_id`s, checks every entry with the
/// exact rules of `place`, skips unchanged entries, and orders both `moved` and
/// `unchanged` by ascending `device_id`.
pub fn plan_place_many(
    catalog: &Catalog,
    placements: &[PlaceEntry],
) -> Result<PlaceManyPlan, LocationError> {
    if placements.is_empty() {
        return Err(LocationError::InvalidBatch(
            "placements must contain between 1 and 64 entries",
        ));
    }
    if placements.len() > MAX_PLACE_MANY {
        return Err(LocationError::InvalidBatch(
            "placements must contain at most 64 entries",
        ));
    }
    let mut seen = BTreeSet::new();
    for entry in placements {
        if !seen.insert(entry.device_id) {
            return Err(LocationError::InvalidBatch(
                "duplicate device_id in placements",
            ));
        }
    }
    let mut moved = Vec::new();
    let mut unchanged = Vec::new();
    for entry in placements {
        let (before, after) =
            resolve_place_target(catalog, entry.device_id, entry.site_id, entry.room_id)?;
        if before == after {
            unchanged.push(entry.device_id);
        } else {
            moved.push(PlaceDelta {
                device_id: entry.device_id,
                before,
                after,
            });
        }
    }
    moved.sort_by_key(|d| d.device_id);
    unchanged.sort();
    let id = moved
        .first()
        .map_or(placements[0].device_id.0, |d| d.device_id.0);
    Ok(PlaceManyPlan {
        moved,
        unchanged,
        id,
    })
}

/// Shared verification helpers used by both pure (`penatia-core`) and durable
/// (`penatia-store`) P2/P3 tests so both layers run identical corpora and
/// deterministic random sequences.
#[doc(hidden)]
pub mod verify_support {
    use super::*;

    /// One name test case shared between Rust and PostgreSQL checks.
    #[derive(Clone, Debug)]
    pub struct NameCase {
        pub label: &'static str,
        pub raw: String,
        /// Expected canonical string after normalization, or `None` if rejected.
        pub canonical: Option<String>,
        /// Whether `raw` itself is already canonical (used for direct SQL `INSERT`
        /// checks where PostgreSQL does not normalize on input).
        pub sql_valid_raw: bool,
    }

    /// Build the complete P2 name corpus covering controls, bidi, all forbidden
    /// Unicode spaces, the four forbidden invisible characters, both permitted
    /// join controls (`U+200C`, `U+200D`), mixed case, Unicode, and 64/65 scalars.
    #[must_use]
    pub fn name_corpus() -> Vec<NameCase> {
        let mut cases = Vec::new();
        fn push_valid(cases: &mut Vec<NameCase>, label: &'static str, raw: &str, canonical: &str) {
            cases.push(NameCase {
                label,
                raw: raw.to_owned(),
                canonical: Some(canonical.to_owned()),
                sql_valid_raw: raw == canonical,
            });
        }
        fn push_invalid(cases: &mut Vec<NameCase>, label: &'static str, raw: String) {
            cases.push(NameCase {
                label,
                raw,
                canonical: None,
                sql_valid_raw: false,
            });
        }

        // Valid canonical and normalized forms.
        push_valid(&mut cases, "simple", "Home", "Home");
        push_valid(
            &mut cases,
            "trim_and_collapse",
            "  Living   Room  ",
            "Living Room",
        );
        push_valid(&mut cases, "mixed_case", "OfFiCe", "OfFiCe");
        push_valid(&mut cases, "non_ascii_upper_preserved", "Café", "Café");
        push_valid(&mut cases, "non_ascii_lower_preserved", "café", "café");
        push_valid(&mut cases, "greek_upper", "Αθήνα", "Αθήνα");
        push_valid(&mut cases, "greek_lower", "αθήνα", "αθήνα");
        push_valid(&mut cases, "cjk", "書斎", "書斎");
        push_valid(
            &mut cases,
            "zwnj_allowed",
            "می\u{200C}خواهم",
            "می\u{200C}خواهم",
        );
        push_valid(
            &mut cases,
            "zwj_emoji_allowed",
            "Lab 👩\u{200D}🔬",
            "Lab 👩\u{200D}🔬",
        );
        let len_64_ascii = "a".repeat(64);
        push_valid(&mut cases, "len_64_ascii", &len_64_ascii, &len_64_ascii);
        let len_64_unicode = "é".repeat(64);
        push_valid(
            &mut cases,
            "len_64_unicode",
            &len_64_unicode,
            &len_64_unicode,
        );
        let len_64_after_trim = format!("   {}   ", "b".repeat(64));
        push_valid(
            &mut cases,
            "len_64_after_trim",
            &len_64_after_trim,
            &"b".repeat(64),
        );

        // Empty / whitespace-only / too long.
        push_invalid(&mut cases, "empty", String::new());
        push_invalid(&mut cases, "spaces_only", "   ".to_owned());
        push_invalid(&mut cases, "len_65_ascii", "a".repeat(65));
        push_invalid(&mut cases, "len_65_unicode", "é".repeat(65));

        // C0 controls (including NUL, tab, LF, CR, US).
        for cp in 0x0000u32..=0x001F {
            let c = char::from_u32(cp).unwrap();
            push_invalid(&mut cases, "c0_control", format!("a{c}b"));
        }
        // DEL and C1 controls (0x7F..=0x9F).
        for cp in 0x007Fu32..=0x009F {
            let c = char::from_u32(cp).unwrap();
            push_invalid(&mut cases, "c1_control", format!("a{c}b"));
        }
        // Bidi controls.
        for cp in [
            0x061Cu32, 0x200E, 0x200F, 0x202A, 0x202B, 0x202C, 0x202D, 0x202E, 0x2066, 0x2067,
            0x2068, 0x2069,
        ] {
            let c = char::from_u32(cp).unwrap();
            push_invalid(&mut cases, "bidi_control", format!("a{c}b"));
        }
        // Forbidden Unicode spaces other than U+0020.
        for cp in [
            0x00A0u32, 0x1680, 0x2000, 0x2001, 0x2002, 0x2003, 0x2004, 0x2005, 0x2006, 0x2007,
            0x2008, 0x2009, 0x200A, 0x2028, 0x2029, 0x202F, 0x205F, 0x3000,
        ] {
            let c = char::from_u32(cp).unwrap();
            push_invalid(&mut cases, "forbidden_space", format!("a{c}b"));
        }
        // The four explicitly forbidden invisible characters.
        for cp in [0x00ADu32, 0x200B, 0x2060, 0xFEFF] {
            let c = char::from_u32(cp).unwrap();
            push_invalid(&mut cases, "forbidden_invisible", format!("a{c}b"));
        }

        cases
    }

    /// Reference model action shared between pure and durable P3 tests.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum ModelAction {
        Location(LocationChange),
        /// Declare (register) a new device with the given ID, or redeclare an existing one.
        Declare {
            device_id: DeviceId,
            name: String,
        },
        /// Retire an active device (detaching placement if assigned).
        Retire {
            device_id: DeviceId,
        },
        /// Repeat a change with an intentionally stale revision.
        StaleLocation {
            expected_revision: i64,
            change: LocationChange,
        },
    }

    /// Expected outcome of a single location change in [`ReferenceModel`].
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct ModelOutcome {
        pub changed: bool,
        pub id: i64,
    }

    /// Expected refusal kind in [`ReferenceModel`], independent of `LocationError` message text.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum ModelError {
        StaleRevision,
        NotFound,
        DuplicateName,
        Limit,
        NotEmpty {
            device_count: usize,
            room_count: usize,
        },
        InvalidName,
        RoomNotInSite,
        InvalidBatch,
    }

    impl From<LocationError> for ModelError {
        fn from(err: LocationError) -> Self {
            match err {
                LocationError::InvalidName => Self::InvalidName,
                LocationError::NotFound(_) => Self::NotFound,
                LocationError::DuplicateName(_) => Self::DuplicateName,
                LocationError::Limit(_) => Self::Limit,
                LocationError::NotEmpty {
                    device_count,
                    room_count,
                } => Self::NotEmpty {
                    device_count,
                    room_count,
                },
                LocationError::RoomNotInSite => Self::RoomNotInSite,
                LocationError::InvalidBatch(_) => Self::InvalidBatch,
            }
        }
    }

    /// Independent reference model over plain maps to check every durable and
    /// pure step against.
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct ReferenceModel {
        pub next_site_id: i64,
        pub next_room_id: i64,
        pub revision: i64,
        pub success_events: usize,
        pub sites: BTreeMap<SiteId, LocationName>,
        pub rooms: BTreeMap<RoomId, (SiteId, LocationName)>,
        /// Active (non-removed) durable devices and their placements.
        pub devices: BTreeMap<DeviceId, Placement>,
        pub removed: BTreeSet<DeviceId>,
    }

    impl ReferenceModel {
        #[must_use]
        pub fn new() -> Self {
            Self {
                next_site_id: 1,
                next_room_id: 1,
                ..Self::default()
            }
        }

        #[must_use]
        pub fn to_catalog(&self) -> Catalog {
            Catalog {
                sites: self
                    .sites
                    .iter()
                    .map(|(id, name)| {
                        (
                            *id,
                            Site {
                                id: *id,
                                name: name.clone(),
                            },
                        )
                    })
                    .collect(),
                rooms: self
                    .rooms
                    .iter()
                    .map(|(id, (site_id, name))| {
                        (
                            *id,
                            Room {
                                id: *id,
                                site_id: *site_id,
                                name: name.clone(),
                            },
                        )
                    })
                    .collect(),
                placements: self.devices.clone(),
            }
        }

        /// Assert all P1/P2 invariants on the reference state itself.
        pub fn assert_invariants(&self) {
            assert!(self.sites.len() <= MAX_SITES);
            let mut site_keys = BTreeSet::new();
            for name in self.sites.values() {
                assert!(site_keys.insert(name.key()), "duplicate site key");
            }
            let mut rooms_per_site: BTreeMap<SiteId, BTreeSet<String>> = BTreeMap::new();
            for (site_id, name) in self.rooms.values() {
                assert!(self.sites.contains_key(site_id), "orphan room");
                let set = rooms_per_site.entry(*site_id).or_default();
                assert!(set.insert(name.key()), "duplicate sibling room key");
                assert!(set.len() <= MAX_ROOMS_PER_SITE);
            }
            for (dev, placement) in &self.devices {
                assert!(!self.removed.contains(dev), "removed device still active");
                match *placement {
                    Placement::Unassigned => {}
                    Placement::Site(s) => assert!(self.sites.contains_key(&s)),
                    Placement::Room(s, r) => {
                        assert!(self.sites.contains_key(&s));
                        let (parent, _) = self.rooms.get(&r).expect("room exists");
                        assert_eq!(*parent, s);
                    }
                }
            }
        }

        /// Outcome kind expected by the independent reference model.
        pub fn expect(
            &self,
            expected_revision: i64,
            change: &LocationChange,
        ) -> Result<ModelOutcome, ModelError> {
            if expected_revision != self.revision {
                return Err(ModelError::StaleRevision);
            }
            match change {
                LocationChange::CreateSite { name } => {
                    let parsed = LocationName::parse(name).map_err(|_| ModelError::InvalidName)?;
                    let key = parsed.key();
                    if self.sites.values().any(|existing| existing.key() == key) {
                        return Err(ModelError::DuplicateName);
                    }
                    if self.sites.len() >= MAX_SITES {
                        return Err(ModelError::Limit);
                    }
                    Ok(ModelOutcome {
                        changed: true,
                        id: self.next_site_id,
                    })
                }
                LocationChange::RenameSite { site_id, name } => {
                    let Some(current) = self.sites.get(site_id) else {
                        return Err(ModelError::NotFound);
                    };
                    let parsed = LocationName::parse(name).map_err(|_| ModelError::InvalidName)?;
                    if current.as_str() == parsed.as_str() {
                        return Ok(ModelOutcome {
                            changed: false,
                            id: site_id.0,
                        });
                    }
                    let key = parsed.key();
                    if self
                        .sites
                        .iter()
                        .any(|(id, existing)| id != site_id && existing.key() == key)
                    {
                        return Err(ModelError::DuplicateName);
                    }
                    Ok(ModelOutcome {
                        changed: true,
                        id: site_id.0,
                    })
                }
                LocationChange::DeleteSite { site_id } => {
                    if !self.sites.contains_key(site_id) {
                        return Err(ModelError::NotFound);
                    }
                    let room_count = self.rooms.values().filter(|(s, _)| s == site_id).count();
                    let device_count = self
                        .devices
                        .values()
                        .filter(|p| p.site_id() == Some(*site_id))
                        .count();
                    if room_count > 0 || device_count > 0 {
                        return Err(ModelError::NotEmpty {
                            device_count,
                            room_count,
                        });
                    }
                    Ok(ModelOutcome {
                        changed: true,
                        id: site_id.0,
                    })
                }
                LocationChange::CreateRoom { site_id, name } => {
                    if !self.sites.contains_key(site_id) {
                        return Err(ModelError::NotFound);
                    }
                    let parsed = LocationName::parse(name).map_err(|_| ModelError::InvalidName)?;
                    let key = parsed.key();
                    if self
                        .rooms
                        .values()
                        .any(|(s, existing)| s == site_id && existing.key() == key)
                    {
                        return Err(ModelError::DuplicateName);
                    }
                    let sibling_count = self.rooms.values().filter(|(s, _)| s == site_id).count();
                    if sibling_count >= MAX_ROOMS_PER_SITE {
                        return Err(ModelError::Limit);
                    }
                    Ok(ModelOutcome {
                        changed: true,
                        id: self.next_room_id,
                    })
                }
                LocationChange::RenameRoom { room_id, name } => {
                    let Some((site_id, current)) = self.rooms.get(room_id) else {
                        return Err(ModelError::NotFound);
                    };
                    let parsed = LocationName::parse(name).map_err(|_| ModelError::InvalidName)?;
                    if current.as_str() == parsed.as_str() {
                        return Ok(ModelOutcome {
                            changed: false,
                            id: room_id.0,
                        });
                    }
                    let key = parsed.key();
                    if self.rooms.iter().any(|(id, (s, existing))| {
                        id != room_id && s == site_id && existing.key() == key
                    }) {
                        return Err(ModelError::DuplicateName);
                    }
                    Ok(ModelOutcome {
                        changed: true,
                        id: room_id.0,
                    })
                }
                LocationChange::DeleteRoom { room_id } => {
                    if !self.rooms.contains_key(room_id) {
                        return Err(ModelError::NotFound);
                    }
                    let device_count = self
                        .devices
                        .values()
                        .filter(|p| p.room_id() == Some(*room_id))
                        .count();
                    if device_count > 0 {
                        return Err(ModelError::NotEmpty {
                            device_count,
                            room_count: 0,
                        });
                    }
                    Ok(ModelOutcome {
                        changed: true,
                        id: room_id.0,
                    })
                }
                LocationChange::Place {
                    device_id,
                    site_id,
                    room_id,
                } => {
                    let Some(current) = self.devices.get(device_id).copied() else {
                        return Err(ModelError::NotFound);
                    };
                    let target = match (*site_id, *room_id) {
                        (None, None) => Placement::Unassigned,
                        (None, Some(_)) => return Err(ModelError::RoomNotInSite),
                        (Some(sid), None) => {
                            if !self.sites.contains_key(&sid) {
                                return Err(ModelError::NotFound);
                            }
                            Placement::Site(sid)
                        }
                        (Some(sid), Some(rid)) => {
                            if !self.sites.contains_key(&sid) {
                                return Err(ModelError::NotFound);
                            }
                            let Some((parent_sid, _)) = self.rooms.get(&rid) else {
                                return Err(ModelError::NotFound);
                            };
                            if *parent_sid != sid {
                                return Err(ModelError::RoomNotInSite);
                            }
                            Placement::Room(sid, rid)
                        }
                    };
                    Ok(ModelOutcome {
                        changed: current != target,
                        id: device_id.0,
                    })
                }
                LocationChange::PlaceMany { placements } => {
                    if placements.is_empty() || placements.len() > MAX_PLACE_MANY {
                        return Err(ModelError::InvalidBatch);
                    }
                    let mut seen = BTreeSet::new();
                    for e in placements {
                        if !seen.insert(e.device_id) {
                            return Err(ModelError::InvalidBatch);
                        }
                    }
                    let mut changed_ids = Vec::new();
                    for e in placements {
                        let Some(current) = self.devices.get(&e.device_id).copied() else {
                            return Err(ModelError::NotFound);
                        };
                        let target = match (e.site_id, e.room_id) {
                            (None, None) => Placement::Unassigned,
                            (None, Some(_)) => return Err(ModelError::RoomNotInSite),
                            (Some(sid), None) => {
                                if !self.sites.contains_key(&sid) {
                                    return Err(ModelError::NotFound);
                                }
                                Placement::Site(sid)
                            }
                            (Some(sid), Some(rid)) => {
                                if !self.sites.contains_key(&sid) {
                                    return Err(ModelError::NotFound);
                                }
                                let Some((parent_sid, _)) = self.rooms.get(&rid) else {
                                    return Err(ModelError::NotFound);
                                };
                                if *parent_sid != sid {
                                    return Err(ModelError::RoomNotInSite);
                                }
                                Placement::Room(sid, rid)
                            }
                        };
                        if current != target {
                            changed_ids.push(e.device_id);
                        }
                    }
                    changed_ids.sort();
                    if let Some(first) = changed_ids.first() {
                        Ok(ModelOutcome {
                            changed: true,
                            id: first.0,
                        })
                    } else {
                        Ok(ModelOutcome {
                            changed: false,
                            id: placements[0].device_id.0,
                        })
                    }
                }
            }
        }

        /// Apply a `LocationChange` directly on the independent reference maps
        /// without calling production `plan_change`.
        pub fn apply_location(
            &mut self,
            expected_revision: i64,
            change: &LocationChange,
        ) -> Result<ModelOutcome, ModelError> {
            let outcome = self.expect(expected_revision, change)?;
            if !outcome.changed {
                return Ok(outcome);
            }
            let mut delta_rev = 1i64;
            let mut delta_events = 1usize;
            match change {
                LocationChange::CreateSite { name } => {
                    let parsed = LocationName::parse(name).expect("validated in expect");
                    let id = SiteId(self.next_site_id);
                    self.next_site_id += 1;
                    self.sites.insert(id, parsed);
                }
                LocationChange::RenameSite { site_id, name } => {
                    let parsed = LocationName::parse(name).expect("validated in expect");
                    self.sites.insert(*site_id, parsed);
                }
                LocationChange::DeleteSite { site_id } => {
                    self.sites.remove(site_id);
                }
                LocationChange::CreateRoom { site_id, name } => {
                    let parsed = LocationName::parse(name).expect("validated in expect");
                    let id = RoomId(self.next_room_id);
                    self.next_room_id += 1;
                    self.rooms.insert(id, (*site_id, parsed));
                }
                LocationChange::RenameRoom { room_id, name } => {
                    let parsed = LocationName::parse(name).expect("validated in expect");
                    let site_id = self.rooms[room_id].0;
                    self.rooms.insert(*room_id, (site_id, parsed));
                }
                LocationChange::DeleteRoom { room_id } => {
                    self.rooms.remove(room_id);
                }
                LocationChange::Place {
                    device_id,
                    site_id,
                    room_id,
                } => {
                    let target = match (*site_id, *room_id) {
                        (None, None) => Placement::Unassigned,
                        (Some(sid), None) => Placement::Site(sid),
                        (Some(sid), Some(rid)) => Placement::Room(sid, rid),
                        (None, Some(_)) => unreachable!("rejected in expect"),
                    };
                    self.devices.insert(*device_id, target);
                }
                LocationChange::PlaceMany { placements } => {
                    let mut count = 0usize;
                    for e in placements {
                        let target = match (e.site_id, e.room_id) {
                            (None, None) => Placement::Unassigned,
                            (Some(sid), None) => Placement::Site(sid),
                            (Some(sid), Some(rid)) => Placement::Room(sid, rid),
                            (None, Some(_)) => unreachable!("rejected in expect"),
                        };
                        if self.devices[&e.device_id] != target {
                            self.devices.insert(e.device_id, target);
                            count += 1;
                        }
                    }
                    delta_rev = i64::try_from(count).expect("batch <= 64");
                    delta_events = count;
                }
            }
            self.revision += delta_rev;
            self.success_events += delta_events;
            self.assert_invariants();
            Ok(outcome)
        }

        /// Declare a device (preserves placement on redeclare; ignores already-removed).
        pub fn declare(&mut self, device_id: DeviceId) {
            if self.removed.contains(&device_id) {
                return;
            }
            self.devices
                .entry(device_id)
                .or_insert(Placement::Unassigned);
            self.assert_invariants();
        }

        /// Retire a device: removes it and bumps revision + success_events once if placed.
        pub fn retire(&mut self, device_id: DeviceId) -> bool {
            let Some(prev) = self.devices.remove(&device_id) else {
                return false;
            };
            self.removed.insert(device_id);
            if prev != Placement::Unassigned {
                self.revision += 1;
                self.success_events += 1;
            }
            self.assert_invariants();
            true
        }
    }

    /// Fixed seed used by both pure (`>=10,000` steps) and durable (`>=1,000` steps) runs.
    pub const MODEL_SEED: u64 = 0x5045_4E41_5449_4103;

    const NAME_POOL: [&str; 16] = [
        "Home",
        "home",
        "  Home  ",
        "Office",
        "Study",
        "Living Room",
        "Café",
        "café",
        "Lab 👩\u{200D}🔬",
        "می\u{200C}خواهم",
        "Room A",
        "Room B",
        "   ",
        "Bad\u{200B}Name",
        "Bad\u{202E}Bidi",
        "Bad\u{0007}Ctrl",
    ];

    /// Deterministic action generator shared verbatim between pure and Postgres model tests.
    /// `pick(n)` returns a uniform value in `0..n`.
    pub fn generate_action(
        model: &ReferenceModel,
        next_device_id: &mut i64,
        pick: &mut impl FnMut(usize) -> usize,
    ) -> ModelAction {
        let sites: Vec<SiteId> = model.sites.keys().copied().collect();
        let rooms: Vec<RoomId> = model.rooms.keys().copied().collect();
        let devs: Vec<DeviceId> = model.devices.keys().copied().collect();
        let removed: Vec<DeviceId> = model.removed.iter().copied().collect();

        let pick_name = |pick: &mut dyn FnMut(usize) -> usize| -> String {
            let idx = pick(NAME_POOL.len() + 6);
            if idx < NAME_POOL.len() {
                NAME_POOL[idx].to_owned()
            } else {
                format!("Gen {}", pick(48))
            }
        };

        let pick_site = |pick: &mut dyn FnMut(usize) -> usize| -> SiteId {
            if !sites.is_empty() && pick(5) != 0 {
                sites[pick(sites.len())]
            } else {
                SiteId(i64::try_from(pick(10) + 1).unwrap_or(1))
            }
        };
        let pick_room = |pick: &mut dyn FnMut(usize) -> usize| -> RoomId {
            if !rooms.is_empty() && pick(5) != 0 {
                rooms[pick(rooms.len())]
            } else {
                RoomId(i64::try_from(pick(16) + 1).unwrap_or(1))
            }
        };
        let pick_device = |pick: &mut dyn FnMut(usize) -> usize| -> DeviceId {
            if !devs.is_empty() && pick(5) != 0 {
                devs[pick(devs.len())]
            } else if !removed.is_empty() && pick(2) == 0 {
                removed[pick(removed.len())]
            } else {
                DeviceId(i64::try_from(pick(16) + 1).unwrap_or(1))
            }
        };

        match pick(12) {
            0 => ModelAction::Location(LocationChange::CreateSite {
                name: pick_name(pick),
            }),
            1 => ModelAction::Location(LocationChange::RenameSite {
                site_id: pick_site(pick),
                name: pick_name(pick),
            }),
            2 => ModelAction::Location(LocationChange::DeleteSite {
                site_id: pick_site(pick),
            }),
            3 => ModelAction::Location(LocationChange::CreateRoom {
                site_id: pick_site(pick),
                name: pick_name(pick),
            }),
            4 => ModelAction::Location(LocationChange::RenameRoom {
                room_id: pick_room(pick),
                name: pick_name(pick),
            }),
            5 => ModelAction::Location(LocationChange::DeleteRoom {
                room_id: pick_room(pick),
            }),
            6..=8 => {
                let device_id = pick_device(pick);
                let (site_id, room_id) = match pick(5) {
                    0 => (None, None),                  // clear
                    1 => (Some(pick_site(pick)), None), // site only
                    2 => {
                        // matching site + room when rooms exist
                        if !rooms.is_empty() {
                            let rid = rooms[pick(rooms.len())];
                            let sid = model.rooms[&rid].0;
                            (Some(sid), Some(rid))
                        } else {
                            (Some(pick_site(pick)), Some(pick_room(pick)))
                        }
                    }
                    3 => (Some(pick_site(pick)), Some(pick_room(pick))), // potentially cross-site
                    _ => (None, Some(pick_room(pick))), // room with null site (422)
                };
                ModelAction::Location(LocationChange::Place {
                    device_id,
                    site_id,
                    room_id,
                })
            }
            9 => {
                // Declare new device, or redeclare existing/removed device.
                let device_id = if devs.len() < 8 && (devs.is_empty() || pick(2) == 0) {
                    let id = DeviceId(*next_device_id);
                    *next_device_id += 1;
                    id
                } else {
                    pick_device(pick)
                };
                ModelAction::Declare {
                    device_id,
                    name: format!("Device {}", device_id.0),
                }
            }
            10 => {
                let device_id = if !devs.is_empty() && devs.len() > 2 {
                    devs[pick(devs.len())]
                } else {
                    pick_device(pick)
                };
                ModelAction::Retire { device_id }
            }
            _ => {
                // Stale revision attempt.
                let stale = if model.revision > 0 && pick(2) == 0 {
                    model.revision - 1
                } else {
                    model.revision + 1
                };
                ModelAction::StaleLocation {
                    expected_revision: stale,
                    change: LocationChange::CreateSite {
                        name: pick_name(pick),
                    },
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use rand::rngs::StdRng;
    use rand::{RngExt, SeedableRng};

    use super::verify_support::*;
    use super::*;

    #[test]
    fn location_names_limits() {
        // P2: shared corpus covers controls, bidi, forbidden spaces, 4 forbidden
        // invisible chars, both permitted join controls, mixed case, Unicode, 64/65.
        let corpus = name_corpus();
        assert!(corpus.len() > 80);
        for case in &corpus {
            let parsed = LocationName::parse(&case.raw);
            match &case.canonical {
                Some(expected) => {
                    let name =
                        parsed.unwrap_or_else(|e| panic!("expected valid for {}: {e}", case.label));
                    assert_eq!(name.as_str(), expected, "case {}", case.label);
                }
                None => {
                    assert_eq!(
                        parsed,
                        Err(LocationError::InvalidName),
                        "expected invalid for {} ({:?})",
                        case.label,
                        case.raw
                    );
                }
            }
        }

        // Case folding: ASCII only, non-ASCII exact.
        assert_eq!(
            LocationName::parse("Home").unwrap().key(),
            LocationName::parse("HOME").unwrap().key()
        );
        assert_ne!(
            LocationName::parse("Café").unwrap().key(),
            LocationName::parse("CAFÉ").unwrap().key()
        );
        assert_ne!(
            LocationName::parse("Αθήνα").unwrap().key(),
            LocationName::parse("αθήνα").unwrap().key()
        );

        // Limits: 32 sites, duplicate checked BEFORE limit, deletion frees capacity.
        let mut model = ReferenceModel::new();
        let mut sut = PureSut::new();
        let apply_both = |model: &mut ReferenceModel,
                          sut: &mut PureSut,
                          change: &LocationChange|
         -> Result<ModelOutcome, ModelError> {
            let expected_rev = model.revision;
            let m = model.apply_location(expected_rev, change);
            let s = sut.apply_location(expected_rev, change);
            assert_eq!(m, s, "model vs plan_change mismatch for {change:?}");
            assert_eq!(model.to_catalog(), sut.catalog);
            assert_eq!(model.revision, sut.revision);
            assert_eq!(model.success_events, sut.success_events);
            m
        };

        for i in 1..=MAX_SITES {
            let out = apply_both(
                &mut model,
                &mut sut,
                &LocationChange::CreateSite {
                    name: format!("Site {i}"),
                },
            )
            .unwrap();
            assert!(out.changed);
        }
        // Duplicate at cap -> DuplicateName (not Limit).
        assert_eq!(
            apply_both(
                &mut model,
                &mut sut,
                &LocationChange::CreateSite {
                    name: "SITE 1".into(),
                },
            ),
            Err(ModelError::DuplicateName)
        );
        // Distinct 33rd site -> Limit.
        assert_eq!(
            apply_both(
                &mut model,
                &mut sut,
                &LocationChange::CreateSite {
                    name: "Site 33".into(),
                },
            ),
            Err(ModelError::Limit)
        );
        // Delete frees capacity.
        apply_both(
            &mut model,
            &mut sut,
            &LocationChange::DeleteSite { site_id: SiteId(1) },
        )
        .unwrap();
        apply_both(
            &mut model,
            &mut sut,
            &LocationChange::CreateSite {
                name: "Site 33".into(),
            },
        )
        .unwrap();

        // 64 rooms in one site, duplicate before limit, deletion frees capacity.
        let sid = SiteId(2);
        for i in 1..=MAX_ROOMS_PER_SITE {
            apply_both(
                &mut model,
                &mut sut,
                &LocationChange::CreateRoom {
                    site_id: sid,
                    name: format!("Room {i}"),
                },
            )
            .unwrap();
        }
        assert_eq!(
            apply_both(
                &mut model,
                &mut sut,
                &LocationChange::CreateRoom {
                    site_id: sid,
                    name: "ROOM 1".into(),
                },
            ),
            Err(ModelError::DuplicateName)
        );
        assert_eq!(
            apply_both(
                &mut model,
                &mut sut,
                &LocationChange::CreateRoom {
                    site_id: sid,
                    name: "Room 65".into(),
                },
            ),
            Err(ModelError::Limit)
        );
        apply_both(
            &mut model,
            &mut sut,
            &LocationChange::DeleteRoom { room_id: RoomId(1) },
        )
        .unwrap();
        apply_both(
            &mut model,
            &mut sut,
            &LocationChange::CreateRoom {
                site_id: sid,
                name: "Room 65".into(),
            },
        )
        .unwrap();

        // Case-only rename is a real change; identical canonical name is a no-op;
        // rename preserves IDs and membership.
        model.declare(DeviceId(10));
        sut.declare(DeviceId(10));
        apply_both(
            &mut model,
            &mut sut,
            &LocationChange::Place {
                device_id: DeviceId(10),
                site_id: Some(sid),
                room_id: Some(RoomId(2)),
            },
        )
        .unwrap();
        let rev_before = model.revision;
        let out = apply_both(
            &mut model,
            &mut sut,
            &LocationChange::RenameSite {
                site_id: sid,
                name: "  Site   2  ".into(),
            },
        )
        .unwrap();
        assert!(!out.changed);
        assert_eq!(model.revision, rev_before);
        let out = apply_both(
            &mut model,
            &mut sut,
            &LocationChange::RenameSite {
                site_id: sid,
                name: "SITE 2".into(),
            },
        )
        .unwrap();
        assert!(out.changed);
        assert_eq!(model.revision, rev_before + 1);
        assert_eq!(
            model.devices[&DeviceId(10)],
            Placement::Room(sid, RoomId(2))
        );
    }

    /// Separate system-under-test state driven exclusively by production `plan_change`
    /// and `LocationDelta` application.
    #[derive(Clone, Debug, Default)]
    struct PureSut {
        catalog: Catalog,
        revision: i64,
        success_events: usize,
        next_site_id: i64,
        next_room_id: i64,
        removed: BTreeSet<DeviceId>,
    }

    impl PureSut {
        fn new() -> Self {
            Self {
                next_site_id: 1,
                next_room_id: 1,
                ..Self::default()
            }
        }

        fn apply_location(
            &mut self,
            expected_revision: i64,
            change: &LocationChange,
        ) -> Result<ModelOutcome, ModelError> {
            if expected_revision != self.revision {
                return Err(ModelError::StaleRevision);
            }
            match plan_change(&self.catalog, change).map_err(ModelError::from)? {
                PlanOutcome::NoOp { id } => Ok(ModelOutcome { changed: false, id }),
                PlanOutcome::Apply(delta) => {
                    let id = match delta {
                        LocationDelta::CreateSite { name } => {
                            let id = SiteId(self.next_site_id);
                            self.next_site_id += 1;
                            self.catalog.sites.insert(id, Site { id, name });
                            id.0
                        }
                        LocationDelta::RenameSite { site_id, after, .. } => {
                            self.catalog.sites.insert(
                                site_id,
                                Site {
                                    id: site_id,
                                    name: after,
                                },
                            );
                            site_id.0
                        }
                        LocationDelta::DeleteSite { site_id, .. } => {
                            self.catalog.sites.remove(&site_id);
                            site_id.0
                        }
                        LocationDelta::CreateRoom { site_id, name, .. } => {
                            let id = RoomId(self.next_room_id);
                            self.next_room_id += 1;
                            self.catalog.rooms.insert(id, Room { id, site_id, name });
                            id.0
                        }
                        LocationDelta::RenameRoom {
                            room_id,
                            site_id,
                            after,
                            ..
                        } => {
                            self.catalog.rooms.insert(
                                room_id,
                                Room {
                                    id: room_id,
                                    site_id,
                                    name: after,
                                },
                            );
                            room_id.0
                        }
                        LocationDelta::DeleteRoom { room_id, .. } => {
                            self.catalog.rooms.remove(&room_id);
                            room_id.0
                        }
                        LocationDelta::Place {
                            device_id, after, ..
                        } => {
                            self.catalog.placements.insert(device_id, after);
                            self.revision += 1;
                            self.success_events += 1;
                            return Ok(ModelOutcome {
                                changed: true,
                                id: device_id.0,
                            });
                        }
                        LocationDelta::PlaceMany(plan) => {
                            let count = plan.moved.len();
                            for d in &plan.moved {
                                self.catalog.placements.insert(d.device_id, d.after);
                            }
                            self.revision += i64::try_from(count).unwrap();
                            self.success_events += count;
                            return Ok(ModelOutcome {
                                changed: true,
                                id: plan.id,
                            });
                        }
                    };
                    self.revision += 1;
                    self.success_events += 1;
                    Ok(ModelOutcome { changed: true, id })
                }
            }
        }

        fn declare(&mut self, device_id: DeviceId) {
            if self.removed.contains(&device_id) {
                return;
            }
            self.catalog
                .placements
                .entry(device_id)
                .or_insert(Placement::Unassigned);
        }

        fn retire(&mut self, device_id: DeviceId) -> bool {
            let Some(prev) = self.catalog.placements.remove(&device_id) else {
                return false;
            };
            self.removed.insert(device_id);
            if prev != Placement::Unassigned {
                self.revision += 1;
                self.success_events += 1;
            }
            true
        }
    }

    #[test]
    fn location_model_sequences() {
        // Part 1: exhaustive short-sequence enumeration (depth 3 over core action space),
        // comparing the independent map model against production `plan_change` + delta state
        // after every prefix.
        let ops_at = |m: &ReferenceModel| -> Vec<LocationChange> {
            let mut ops = vec![
                LocationChange::CreateSite {
                    name: "Home".into(),
                },
                LocationChange::CreateSite {
                    name: "Office".into(),
                },
                LocationChange::Place {
                    device_id: DeviceId(1),
                    site_id: None,
                    room_id: None,
                },
                LocationChange::Place {
                    device_id: DeviceId(1),
                    site_id: None,
                    room_id: Some(RoomId(1)),
                },
            ];
            for &sid in m.sites.keys() {
                ops.push(LocationChange::RenameSite {
                    site_id: sid,
                    name: "HOME".into(),
                });
                ops.push(LocationChange::DeleteSite { site_id: sid });
                ops.push(LocationChange::CreateRoom {
                    site_id: sid,
                    name: "Study".into(),
                });
                ops.push(LocationChange::Place {
                    device_id: DeviceId(1),
                    site_id: Some(sid),
                    room_id: None,
                });
            }
            for (&rid, (sid, _)) in &m.rooms {
                ops.push(LocationChange::RenameRoom {
                    room_id: rid,
                    name: "STUDY".into(),
                });
                ops.push(LocationChange::DeleteRoom { room_id: rid });
                ops.push(LocationChange::Place {
                    device_id: DeviceId(1),
                    site_id: Some(*sid),
                    room_id: Some(rid),
                });
                for &other_sid in m.sites.keys() {
                    if other_sid != *sid {
                        ops.push(LocationChange::Place {
                            device_id: DeviceId(1),
                            site_id: Some(other_sid),
                            room_id: Some(rid),
                        });
                    }
                }
            }
            ops
        };

        let mut base_model = ReferenceModel::new();
        let mut base_sut = PureSut::new();
        base_model.declare(DeviceId(1));
        base_sut.declare(DeviceId(1));
        let mut enumerated = 0usize;
        let mut prefix = Vec::new();
        fn dfs(
            model: &ReferenceModel,
            sut: &PureSut,
            depth: usize,
            ops_at: &impl Fn(&ReferenceModel) -> Vec<LocationChange>,
            prefix: &mut Vec<LocationChange>,
            count: &mut usize,
        ) {
            if depth == 0 {
                return;
            }
            for op in ops_at(model) {
                prefix.push(op.clone());
                let mut next_model = model.clone();
                let mut next_sut = sut.clone();
                let before_rev = next_model.revision;
                let before_events = next_model.success_events;
                let before_catalog = next_sut.catalog.clone();
                *count += 1;

                let model_res = next_model.apply_location(before_rev, &op);
                let sut_res = next_sut.apply_location(before_rev, &op);
                assert_eq!(
                    model_res, sut_res,
                    "depth-3 outcome mismatch at prefix {prefix:?}"
                );
                assert_eq!(
                    next_model.to_catalog(),
                    next_sut.catalog,
                    "depth-3 state mismatch at prefix {prefix:?}"
                );
                assert_eq!(
                    next_model.revision, next_sut.revision,
                    "depth-3 revision mismatch at prefix {prefix:?}"
                );
                assert_eq!(
                    next_model.success_events, next_sut.success_events,
                    "depth-3 event count mismatch at prefix {prefix:?}"
                );
                match model_res {
                    Ok(ModelOutcome { changed: true, .. }) => {
                        assert_eq!(next_sut.revision, before_rev + 1);
                        assert_eq!(next_sut.success_events, before_events + 1);
                    }
                    Ok(ModelOutcome { changed: false, .. }) | Err(_) => {
                        assert_eq!(next_sut.revision, before_rev);
                        assert_eq!(next_sut.success_events, before_events);
                        assert_eq!(next_sut.catalog, before_catalog);
                    }
                }
                next_model.assert_invariants();
                dfs(&next_model, &next_sut, depth - 1, ops_at, prefix, count);
                prefix.pop();
            }
        }
        dfs(
            &base_model,
            &base_sut,
            3,
            &ops_at,
            &mut prefix,
            &mut enumerated,
        );
        assert!(enumerated >= 100, "enumerated {enumerated} transitions");

        // Part 2: >=10,000 deterministic seeded random steps using the shared generator,
        // comparing independent `ReferenceModel` against `PureSut` (`plan_change` + delta)
        // on every step with reproducible seed and prefix reporting.
        let mut rng = StdRng::seed_from_u64(MODEL_SEED);
        let mut model = ReferenceModel::new();
        let mut sut = PureSut::new();
        let mut next_device_id = 1i64;
        let steps = 10_000usize;
        let mut applied_count = 0usize;
        let mut history: Vec<ModelAction> = Vec::with_capacity(steps);
        for step in 0..steps {
            let action =
                generate_action(&model, &mut next_device_id, &mut |n| rng.random_range(0..n));
            history.push(action.clone());
            let before_rev = model.revision;
            let before_events = model.success_events;
            let before_catalog = sut.catalog.clone();
            match action {
                ModelAction::Location(ref change) => {
                    let model_res = model.apply_location(before_rev, change);
                    let sut_res = sut.apply_location(before_rev, change);
                    assert_eq!(
                        model_res,
                        sut_res,
                        "seed={MODEL_SEED:#x} step={step} outcome mismatch; tail={:?}",
                        &history[history.len().saturating_sub(8)..]
                    );
                    match model_res {
                        Ok(ModelOutcome { changed: true, .. }) => {
                            applied_count += 1;
                            assert_eq!(
                                sut.revision,
                                before_rev + 1,
                                "seed={MODEL_SEED:#x} step={step}"
                            );
                            assert_eq!(
                                sut.success_events,
                                before_events + 1,
                                "seed={MODEL_SEED:#x} step={step}"
                            );
                        }
                        Ok(ModelOutcome { changed: false, .. }) | Err(_) => {
                            assert_eq!(
                                sut.revision, before_rev,
                                "seed={MODEL_SEED:#x} step={step}"
                            );
                            assert_eq!(
                                sut.success_events, before_events,
                                "seed={MODEL_SEED:#x} step={step}"
                            );
                            assert_eq!(
                                sut.catalog, before_catalog,
                                "seed={MODEL_SEED:#x} step={step}"
                            );
                        }
                    }
                }
                ModelAction::StaleLocation {
                    expected_revision,
                    ref change,
                } => {
                    let model_res = model.apply_location(expected_revision, change);
                    let sut_res = sut.apply_location(expected_revision, change);
                    assert_eq!(
                        model_res,
                        Err(ModelError::StaleRevision),
                        "seed={MODEL_SEED:#x} step={step}"
                    );
                    assert_eq!(
                        sut_res,
                        Err(ModelError::StaleRevision),
                        "seed={MODEL_SEED:#x} step={step}"
                    );
                    assert_eq!(sut.revision, before_rev, "seed={MODEL_SEED:#x} step={step}");
                    assert_eq!(
                        sut.success_events, before_events,
                        "seed={MODEL_SEED:#x} step={step}"
                    );
                    assert_eq!(
                        sut.catalog, before_catalog,
                        "seed={MODEL_SEED:#x} step={step}"
                    );
                }
                ModelAction::Declare { device_id, .. } => {
                    model.declare(device_id);
                    sut.declare(device_id);
                }
                ModelAction::Retire { device_id } => {
                    assert_eq!(
                        model.retire(device_id),
                        sut.retire(device_id),
                        "seed={MODEL_SEED:#x} step={step}"
                    );
                }
            }
            assert_eq!(
                model.to_catalog(),
                sut.catalog,
                "seed={MODEL_SEED:#x} step={step} catalog mismatch; tail={:?}",
                &history[history.len().saturating_sub(8)..]
            );
            assert_eq!(
                model.revision, sut.revision,
                "seed={MODEL_SEED:#x} step={step} revision mismatch"
            );
            assert_eq!(
                model.success_events, sut.success_events,
                "seed={MODEL_SEED:#x} step={step} success_events mismatch"
            );
            model.assert_invariants();
        }
        assert!(
            applied_count > 500,
            "too few applied steps: {applied_count}"
        );
        eprintln!(
            "location_model_sequences: depth=3 enumerated={enumerated}, seed={MODEL_SEED:#x}, steps={steps}, applied={applied_count}, final_rev={}",
            model.revision
        );
    }

    #[test]
    fn place_many_properties_against_reference_model() {
        // Explicit boundary checks: 0 entries, 65 entries, duplicate device_id,
        // atomicity on one invalid entry, skip-unchanged, and ascending device ordering.
        let mut catalog = Catalog::default();
        catalog.sites.insert(
            SiteId(1),
            Site {
                id: SiteId(1),
                name: LocationName::parse("Home").unwrap(),
            },
        );
        catalog.sites.insert(
            SiteId(2),
            Site {
                id: SiteId(2),
                name: LocationName::parse("Office").unwrap(),
            },
        );
        catalog.rooms.insert(
            RoomId(1),
            Room {
                id: RoomId(1),
                site_id: SiteId(1),
                name: LocationName::parse("Study").unwrap(),
            },
        );
        catalog.rooms.insert(
            RoomId(2),
            Room {
                id: RoomId(2),
                site_id: SiteId(2),
                name: LocationName::parse("Lab").unwrap(),
            },
        );
        for id in 1..=65 {
            catalog
                .placements
                .insert(DeviceId(id), Placement::Unassigned);
        }

        // 0 entries -> InvalidBatch
        assert!(matches!(
            plan_place_many(&catalog, &[]),
            Err(LocationError::InvalidBatch(_))
        ));

        // 65 entries -> InvalidBatch
        let too_many: Vec<PlaceEntry> = (1..=65)
            .map(|id| PlaceEntry {
                device_id: DeviceId(id),
                site_id: Some(SiteId(1)),
                room_id: None,
            })
            .collect();
        assert!(matches!(
            plan_place_many(&catalog, &too_many),
            Err(LocationError::InvalidBatch(_))
        ));

        // 64 entries -> accepted and sorted ascending
        let max_batch: Vec<PlaceEntry> = (1..=64)
            .rev()
            .map(|id| PlaceEntry {
                device_id: DeviceId(id),
                site_id: Some(SiteId(1)),
                room_id: None,
            })
            .collect();
        let plan = plan_place_many(&catalog, &max_batch).unwrap();
        assert_eq!(plan.moved.len(), 64);
        assert!(plan.unchanged.is_empty());
        assert_eq!(plan.id, 1);
        assert!(
            plan.moved
                .windows(2)
                .all(|w| w[0].device_id < w[1].device_id)
        );

        // Duplicate device_id -> InvalidBatch
        assert!(matches!(
            plan_place_many(
                &catalog,
                &[
                    PlaceEntry {
                        device_id: DeviceId(5),
                        site_id: Some(SiteId(1)),
                        room_id: None,
                    },
                    PlaceEntry {
                        device_id: DeviceId(5),
                        site_id: Some(SiteId(2)),
                        room_id: None,
                    },
                ],
            ),
            Err(LocationError::InvalidBatch(_))
        ));

        // All unchanged -> moved empty, id = first request entry
        let noop = plan_place_many(
            &catalog,
            &[
                PlaceEntry {
                    device_id: DeviceId(9),
                    site_id: None,
                    room_id: None,
                },
                PlaceEntry {
                    device_id: DeviceId(3),
                    site_id: None,
                    room_id: None,
                },
            ],
        )
        .unwrap();
        assert!(noop.moved.is_empty());
        assert_eq!(noop.unchanged, vec![DeviceId(3), DeviceId(9)]);
        assert_eq!(noop.id, 9);

        // Randomized property test: 5,000 steps mixing single ops and PlaceMany batches
        // (valid, mixed unchanged, invalid entries, duplicates, stale revisions).
        let mut rng = StdRng::seed_from_u64(MODEL_SEED ^ 0x2121_2121);
        let mut model = ReferenceModel::new();
        let mut sut = PureSut::new();
        for id in 1..=12 {
            model.declare(DeviceId(id));
            sut.declare(DeviceId(id));
        }
        // Seed 3 sites and 4 rooms
        for name in ["Home", "Office", "Annex"] {
            let rev = model.revision;
            let c = LocationChange::CreateSite { name: name.into() };
            assert_eq!(model.apply_location(rev, &c), sut.apply_location(rev, &c));
        }
        for (sid, name) in [(1, "Study"), (1, "Studio"), (2, "Lab"), (3, "Bay")] {
            let rev = model.revision;
            let c = LocationChange::CreateRoom {
                site_id: SiteId(sid),
                name: name.into(),
            };
            assert_eq!(model.apply_location(rev, &c), sut.apply_location(rev, &c));
        }

        let mut batches_applied = 0usize;
        let mut batches_noop = 0usize;
        let mut batches_rejected = 0usize;
        for step in 0..5_000usize {
            let before_rev = model.revision;
            let before_events = model.success_events;
            let before_catalog = sut.catalog.clone();

            let sites: Vec<SiteId> = model.sites.keys().copied().collect();
            let rooms: Vec<(RoomId, SiteId)> = model
                .rooms
                .iter()
                .map(|(rid, (sid, _))| (*rid, *sid))
                .collect();

            let count = if rng.random_range(0..20) == 0 {
                0
            } else {
                rng.random_range(1..=8)
            };
            let mut entries: Vec<PlaceEntry> = Vec::with_capacity(count);
            let mut used = BTreeSet::new();
            let inject_dup = count >= 2 && rng.random_range(0..15) == 0;
            for i in 0..count {
                let dev_id = if inject_dup && i == count - 1 {
                    entries[0].device_id
                } else {
                    let mut candidate = DeviceId(rng.random_range(1..=14));
                    if !inject_dup {
                        while !used.insert(candidate) {
                            candidate = DeviceId(rng.random_range(1..=16));
                        }
                    }
                    candidate
                };
                let (site_id, room_id) = match rng.random_range(0..6) {
                    0 => (None, None),
                    1 => (Some(sites[rng.random_range(0..sites.len())]), None),
                    2 | 3 => {
                        let (rid, sid) = rooms[rng.random_range(0..rooms.len())];
                        (Some(sid), Some(rid))
                    }
                    4 => {
                        // Potentially cross-site or nonexistent room/site.
                        let sid = SiteId(rng.random_range(1..=4));
                        let rid = RoomId(rng.random_range(1..=5));
                        (Some(sid), Some(rid))
                    }
                    _ => (None, Some(RoomId(1))), // room without site
                };
                entries.push(PlaceEntry {
                    device_id: dev_id,
                    site_id,
                    room_id,
                });
            }

            let expected_rev = if rng.random_range(0..12) == 0 {
                before_rev.saturating_sub(1).max(0) + i64::from(before_rev == 0)
            } else {
                before_rev
            };

            let change = LocationChange::PlaceMany {
                placements: entries.clone(),
            };
            let m = model.apply_location(expected_rev, &change);
            let s = sut.apply_location(expected_rev, &change);
            assert_eq!(m, s, "step {step}: {entries:?}");
            assert_eq!(model.to_catalog(), sut.catalog, "step {step}");
            assert_eq!(model.revision, sut.revision, "step {step}");
            assert_eq!(model.success_events, sut.success_events, "step {step}");

            match m {
                Ok(ModelOutcome { changed: true, id }) => {
                    batches_applied += 1;
                    let moved_count = sut.revision - before_rev;
                    assert!(moved_count >= 1 && moved_count <= count as i64);
                    assert_eq!(sut.success_events - before_events, moved_count as usize);
                    // `id` must be the smallest moved device id.
                    let min_changed = before_catalog
                        .placements
                        .iter()
                        .filter(|(did, before)| sut.catalog.placements.get(did) != Some(*before))
                        .map(|(did, _)| did.0)
                        .min()
                        .unwrap();
                    assert_eq!(id, min_changed, "step {step}");
                }
                Ok(ModelOutcome { changed: false, id }) => {
                    batches_noop += 1;
                    assert_eq!(sut.revision, before_rev);
                    assert_eq!(sut.success_events, before_events);
                    assert_eq!(sut.catalog, before_catalog);
                    assert_eq!(id, entries[0].device_id.0);
                }
                Err(_) => {
                    batches_rejected += 1;
                    // Atomicity: any error leaves catalog, revision and events untouched.
                    assert_eq!(sut.revision, before_rev);
                    assert_eq!(sut.success_events, before_events);
                    assert_eq!(sut.catalog, before_catalog);
                }
            }
            model.assert_invariants();
        }
        assert!(batches_applied > 500, "applied={batches_applied}");
        assert!(batches_noop > 20, "noop={batches_noop}");
        assert!(batches_rejected > 500, "rejected={batches_rejected}");
    }
}
