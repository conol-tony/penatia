//! The vocabulary: Device → Endpoint → Capability (RFC 0001, DR-0007).

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize, Serializer};

/// Milliseconds since the Unix epoch.
pub type UnixMillis = i64;

/// A Device in the Home. `app.devices.id`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct DeviceId(pub i64);

/// One capability instance on one endpoint of one device. `app.capabilities.id`
/// and `telemetry.telemetry.metric_id`: the telemetry key is the instance, so
/// two endpoints carrying the same cluster never collide.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct SeriesId(pub i64);

/// The type of a capability: a Matter cluster id plus attribute id, or a
/// namespaced extension where no Matter cluster exists.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CapabilityId {
    Matter {
        cluster: u32,
        attribute: u32,
    },
    /// `x.<vendor>.<name>`; build it with [`CapabilityId::extension`].
    Extension(String),
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ModelError {
    #[error("`{0}` is not a capability id: expected `0xCCCC/0xAAAA` or `x.<vendor>.<name>`")]
    BadCapabilityId(String),
    #[error("a device cannot go from {from:?} to {to:?}")]
    BadTransition { from: Lifecycle, to: Lifecycle },
}

impl CapabilityId {
    pub const fn matter(cluster: u32, attribute: u32) -> Self {
        Self::Matter { cluster, attribute }
    }

    /// An extension capability. The name must be `x.<vendor>.<name>` with
    /// lower-case ASCII letters, digits, `-` and `_` in each segment.
    pub fn extension(name: &str) -> Result<Self, ModelError> {
        let bad = || ModelError::BadCapabilityId(name.to_owned());
        let rest = name.strip_prefix("x.").ok_or_else(bad)?;
        let segments: Vec<&str> = rest.split('.').collect();
        let segment_ok = |s: &&str| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        };
        if segments.len() < 2 || !segments.iter().all(segment_ok) {
            return Err(bad());
        }
        Ok(Self::Extension(name.to_owned()))
    }
}

impl fmt::Display for CapabilityId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Matter { cluster, attribute } => write!(f, "{cluster:#06x}/{attribute:#06x}"),
            Self::Extension(name) => f.write_str(name),
        }
    }
}

impl FromStr for CapabilityId {
    type Err = ModelError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.starts_with("x.") {
            return Self::extension(s);
        }
        let bad = || ModelError::BadCapabilityId(s.to_owned());
        let (cluster, attribute) = s.split_once('/').ok_or_else(bad)?;
        let hex = |part: &str| {
            let digits = part.strip_prefix("0x").ok_or_else(bad)?;
            u32::from_str_radix(digits, 16).map_err(|_| bad())
        };
        Ok(Self::matter(hex(cluster)?, hex(attribute)?))
    }
}

impl Serialize for CapabilityId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// A capability value in human units (°C, %, hPa).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
}

impl Value {
    /// The number stored in `telemetry.telemetry.value`. Text and null have no
    /// telemetry encoding yet (the value typing of the telemetry table is an
    /// open design question).
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Bool(b) => Some(f64::from(u8::from(*b))),
            // Telemetry is double precision; integers beyond 2^53 lose precision.
            #[allow(clippy::cast_precision_loss)]
            Self::Int(i) => Some(*i as f64),
            Self::Float(f) => Some(*f),
            Self::Null | Self::Text(_) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ValueType {
    Bool,
    Int,
    Float,
    Text,
}

/// Matter attribute access semantics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Access {
    pub readable: bool,
    pub writable: bool,
    pub reportable: bool,
    pub nullable: bool,
}

impl Access {
    pub const READ: Self = Self {
        readable: true,
        writable: false,
        reportable: true,
        nullable: false,
    };
    pub const READ_WRITE: Self = Self {
        readable: true,
        writable: true,
        reportable: true,
        nullable: false,
    };

    #[must_use]
    pub const fn nullable(mut self) -> Self {
        self.nullable = true;
        self
    }
}

/// Where a value comes from. Provisional: RFC 0003 names the need and leaves
/// the model unsettled.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Fidelity {
    /// The device said so.
    Reported,
    /// Nothing reports back (IR, open-loop): the value is the last command
    /// sent, and may be wrong.
    Assumed,
}

/// Optional vocabulary supplied by a plugin. Descriptive only. Validation
/// and authorization still use the declared schema and the caller's grants.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilityInfo {
    pub label: String,
    #[serde(default)]
    pub choices: Vec<Choice>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Choice {
    /// Surface this state even when it is not a headline reading.
    #[serde(default)]
    pub warning: bool,
    pub value: Value,
    pub label: String,
}

/// The schema of one capability on one endpoint.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CapabilitySchema {
    pub id: CapabilityId,
    pub value_type: ValueType,
    pub access: Access,
    pub unit: Option<String>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub fidelity: Fidelity,
}

/// One capability instance, addressed the way a caller sees it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
pub struct CapabilityRef {
    pub device: DeviceId,
    pub endpoint: u16,
    pub capability: CapabilityId,
}

/// Privilege levels, borrowed from Matter's access-control vocabulary. Ordered:
/// a higher level includes the lower ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Privilege {
    View,
    Operate,
    Manage,
    Admin,
}

/// Who is asking. The relay is not a principal: it only carries bytes.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Principal {
    User(i64),
    Agent(i64),
    /// A second-tier (out-of-process) integration, by plugin id.
    Integration(String),
}

/// `Discovered → Adopted → Ready ⇄ Unavailable → Disabled → Removed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Lifecycle {
    Discovered,
    Adopted,
    Ready,
    Unavailable,
    Disabled,
    Removed,
}

impl Lifecycle {
    /// The exits listed in the Object lifecycle note. "Forget" on a discovered
    /// device is modelled as `Removed`.
    pub fn can_become(self, to: Self) -> bool {
        use Lifecycle::{Adopted, Disabled, Discovered, Ready, Removed, Unavailable};
        matches!(
            (self, to),
            (Discovered, Adopted | Removed)
                | (Adopted, Ready)
                | (Ready, Unavailable | Disabled | Removed)
                | (Unavailable | Disabled, Ready | Removed)
        )
    }

    /// Whether commands may be sent.
    pub fn accepts_commands(self) -> bool {
        matches!(self, Self::Ready | Self::Unavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matter_ids_print_and_parse_as_hex_pairs() {
        let id = CapabilityId::matter(0x0402, 0x0000);
        assert_eq!(id.to_string(), "0x0402/0x0000");
        assert_eq!("0x0402/0x0000".parse::<CapabilityId>(), Ok(id));
    }

    #[test]
    fn extensions_must_be_namespaced() {
        assert!(CapabilityId::extension("x.daikin.econo").is_ok());
        for bad in [
            "econo",
            "x.daikin",
            "x..econo",
            "x.Daikin.econo",
            "y.daikin.econo",
        ] {
            assert!(CapabilityId::extension(bad).is_err(), "{bad} was accepted");
        }
        assert!("temperature".parse::<CapabilityId>().is_err());
        assert!("0x0402".parse::<CapabilityId>().is_err());
    }

    #[test]
    fn privileges_are_ordered() {
        assert!(Privilege::View < Privilege::Operate);
        assert!(Privilege::Operate < Privilege::Manage);
        assert!(Privilege::Manage < Privilege::Admin);
    }

    #[test]
    fn lifecycle_follows_the_documented_exits() {
        use Lifecycle::*;
        assert!(Discovered.can_become(Adopted));
        assert!(Ready.can_become(Unavailable));
        assert!(Unavailable.can_become(Ready));
        assert!(Disabled.can_become(Ready));
        assert!(!Discovered.can_become(Ready));
        assert!(!Removed.can_become(Ready));
        assert!(!Disabled.accepts_commands());
    }

    #[test]
    fn values_serialise_as_plain_json() {
        let values = vec![
            Value::Null,
            Value::Bool(true),
            Value::Float(24.5),
            Value::Int(3),
        ];
        assert_eq!(
            serde_json::to_string(&values).unwrap(),
            "[null,true,24.5,3]"
        );
        assert_eq!(Value::Bool(true).as_f64(), Some(1.0));
        assert_eq!(Value::Text("cool".into()).as_f64(), None);
    }
}
