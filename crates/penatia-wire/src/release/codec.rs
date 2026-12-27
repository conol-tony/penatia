//! Strict wire codec for the `au1` in-band agent update control protocol.
//!
//! All control messages travel inside authenticated P1 frames (`<tag> <body>\n`).
//! Bodies are exact ASCII tokens separated by single spaces, bounded to
//! [`MAX_BODY`] = `MAX_LINE - 66` = 958 bytes.

use std::fmt;
use std::str::FromStr;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use super::keys::{KeyId, MAX_TRUSTED_KEYS};
use super::{MAX_ARTIFACT_SIZE, Manifest, ReleaseError, SignedRelease, Target, Version};

/// Maximum payload bytes inside a P1 line (`1024 - 64 tag - 1 space - 1 LF`).
pub const MAX_BODY: usize = crate::MAX_LINE - 66;
/// Raw payload bytes per `au1 data` chunk (encodes to at most 920 base64 chars).
pub const CHUNK_SIZE: usize = 690;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mode {
    Auto,
    Notify,
    Off,
    Manual,
}

impl Mode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Notify => "notify",
            Self::Off => "off",
            Self::Manual => "manual",
        }
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Mode {
    type Err = ReleaseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "auto" => Ok(Self::Auto),
            "notify" => Ok(Self::Notify),
            "off" => Ok(Self::Off),
            "manual" => Ok(Self::Manual),
            _ => Err(ReleaseError::InvalidControl),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UpdateState {
    Idle,
    Available,
    Downloading,
    Staged,
    Probation,
    Applied,
    Failed,
    RolledBack,
}

impl UpdateState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Available => "available",
            Self::Downloading => "downloading",
            Self::Staged => "staged",
            Self::Probation => "probation",
            Self::Applied => "applied",
            Self::Failed => "failed",
            Self::RolledBack => "rolled-back",
        }
    }
}

impl fmt::Display for UpdateState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for UpdateState {
    type Err = ReleaseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "idle" => Ok(Self::Idle),
            "available" => Ok(Self::Available),
            "downloading" => Ok(Self::Downloading),
            "staged" => Ok(Self::Staged),
            "probation" => Ok(Self::Probation),
            "applied" => Ok(Self::Applied),
            "failed" => Ok(Self::Failed),
            "rolled-back" => Ok(Self::RolledBack),
            _ => Err(ReleaseError::InvalidControl),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReasonCode {
    Sig,
    Digest,
    Size,
    Target,
    Downgrade,
    Format,
    Offset,
    Io,
    Space,
    Selftest,
    Swap,
    Exec,
    Probation,
    Gone,
    Timeout,
    Config,
    History,
    Unsupported,
}

impl ReasonCode {
    pub const ALL: [Self; 18] = [
        Self::Sig,
        Self::Digest,
        Self::Size,
        Self::Target,
        Self::Downgrade,
        Self::Format,
        Self::Offset,
        Self::Io,
        Self::Space,
        Self::Selftest,
        Self::Swap,
        Self::Exec,
        Self::Probation,
        Self::Gone,
        Self::Timeout,
        Self::Config,
        Self::History,
        Self::Unsupported,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sig => "sig",
            Self::Digest => "digest",
            Self::Size => "size",
            Self::Target => "target",
            Self::Downgrade => "downgrade",
            Self::Format => "format",
            Self::Offset => "offset",
            Self::Io => "io",
            Self::Space => "space",
            Self::Selftest => "selftest",
            Self::Swap => "swap",
            Self::Exec => "exec",
            Self::Probation => "probation",
            Self::Gone => "gone",
            Self::Timeout => "timeout",
            Self::Config => "config",
            Self::History => "history",
            Self::Unsupported => "unsupported",
        }
    }
}

impl fmt::Display for ReasonCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ReasonCode {
    type Err = ReleaseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "sig" => Ok(Self::Sig),
            "digest" => Ok(Self::Digest),
            "size" => Ok(Self::Size),
            "target" => Ok(Self::Target),
            "downgrade" => Ok(Self::Downgrade),
            "format" => Ok(Self::Format),
            "offset" => Ok(Self::Offset),
            "io" => Ok(Self::Io),
            "space" => Ok(Self::Space),
            "selftest" => Ok(Self::Selftest),
            "swap" => Ok(Self::Swap),
            "exec" => Ok(Self::Exec),
            "probation" => Ok(Self::Probation),
            "gone" => Ok(Self::Gone),
            "timeout" => Ok(Self::Timeout),
            "config" => Ok(Self::Config),
            "history" => Ok(Self::History),
            "unsupported" => Ok(Self::Unsupported),
            _ => Err(ReleaseError::InvalidControl),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub version: Version,
    pub target: Target,
    pub key_ids: Vec<KeyId>,
    pub mode: Mode,
    pub state: UpdateState,
    pub subject: Option<Version>,
    pub code: Option<ReasonCode>,
}

impl Check {
    pub fn validate(&self) -> Result<(), ReleaseError> {
        if self.key_ids.len() > MAX_TRUSTED_KEYS {
            return Err(ReleaseError::InvalidControl);
        }
        for pair in self.key_ids.windows(2) {
            if pair[0] >= pair[1] {
                return Err(ReleaseError::InvalidControl);
            }
        }
        match self.state {
            UpdateState::Idle => {
                if self.subject.is_some() {
                    return Err(ReleaseError::InvalidControl);
                }
            }
            UpdateState::Available
            | UpdateState::Downloading
            | UpdateState::Staged
            | UpdateState::Probation
            | UpdateState::Applied
            | UpdateState::RolledBack => {
                if self.subject.is_none() {
                    return Err(ReleaseError::InvalidControl);
                }
            }
            UpdateState::Failed => {}
        }
        match self.state {
            UpdateState::Failed | UpdateState::RolledBack => {
                if self.code.is_none() {
                    return Err(ReleaseError::InvalidControl);
                }
            }
            _ => {
                if self.code.is_some() && self.mode != Mode::Manual {
                    return Err(ReleaseError::InvalidControl);
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlRequest {
    Check(Check),
    Get { sha256: [u8; 32], offset: u32 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlResponse {
    None,
    Offer(SignedRelease),
    Data { offset: u32, bytes: Vec<u8> },
    Gone,
    Busy,
}

pub(crate) fn parse_canonical_u32(s: &str) -> Result<u32, ReleaseError> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ReleaseError::InvalidControl);
    }
    if s.len() > 1 && s.starts_with('0') {
        return Err(ReleaseError::InvalidControl);
    }
    s.parse::<u32>().map_err(|_| ReleaseError::InvalidControl)
}

fn check_line_budget(body: &[u8]) -> Result<(), ReleaseError> {
    if body.is_empty() || body.len() > MAX_BODY || body.contains(&b'\n') || body.contains(&b'\r') {
        return Err(ReleaseError::InvalidControl);
    }
    Ok(())
}

impl ControlRequest {
    pub fn encode(&self) -> Result<String, ReleaseError> {
        let out = match self {
            Self::Check(check) => {
                check.validate()?;
                let keys = if check.key_ids.is_empty() {
                    "-".to_owned()
                } else {
                    check
                        .key_ids
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(",")
                };
                let subject = check
                    .subject
                    .map_or_else(|| "-".to_owned(), |v| v.to_string());
                let code = check.code.map_or("-", ReasonCode::as_str);
                format!(
                    "au1 check {} {} {} {} {} {} {} {}",
                    check.version,
                    check.target.os(),
                    check.target.arch(),
                    keys,
                    check.mode,
                    check.state,
                    subject,
                    code
                )
            }
            Self::Get { sha256, offset } => {
                if *offset >= MAX_ARTIFACT_SIZE {
                    return Err(ReleaseError::InvalidControl);
                }
                format!("au1 get {} {offset}", hex::encode(sha256))
            }
        };
        check_line_budget(out.as_bytes())?;
        Ok(out)
    }

    pub fn decode(body: &[u8]) -> Result<Self, ReleaseError> {
        check_line_budget(body)?;
        let text = std::str::from_utf8(body).map_err(|_| ReleaseError::InvalidControl)?;
        if !text.is_ascii() {
            return Err(ReleaseError::InvalidControl);
        }
        let tokens: Vec<&str> = text.split(' ').collect();
        if tokens.first().copied() != Some("au1") {
            return Err(ReleaseError::InvalidControl);
        }
        let parsed = match tokens.get(1).copied() {
            Some("check") => {
                if tokens.len() != 10 {
                    return Err(ReleaseError::InvalidControl);
                }
                let version: Version = tokens[2]
                    .parse()
                    .map_err(|_| ReleaseError::InvalidControl)?;
                let target = Target::from_os_arch(tokens[3], tokens[4])
                    .map_err(|_| ReleaseError::InvalidControl)?;
                let key_ids = if tokens[5] == "-" {
                    Vec::new()
                } else {
                    let parts: Vec<&str> = tokens[5].split(',').collect();
                    if parts.is_empty() || parts.len() > MAX_TRUSTED_KEYS {
                        return Err(ReleaseError::InvalidControl);
                    }
                    let mut ids = Vec::with_capacity(parts.len());
                    for p in parts {
                        ids.push(
                            p.parse::<KeyId>()
                                .map_err(|_| ReleaseError::InvalidControl)?,
                        );
                    }
                    ids
                };
                let mode: Mode = tokens[6].parse()?;
                let state: UpdateState = tokens[7].parse()?;
                let subject = if tokens[8] == "-" {
                    None
                } else {
                    Some(
                        tokens[8]
                            .parse::<Version>()
                            .map_err(|_| ReleaseError::InvalidControl)?,
                    )
                };
                let code = if tokens[9] == "-" {
                    None
                } else {
                    Some(tokens[9].parse::<ReasonCode>()?)
                };
                let check = Check {
                    version,
                    target,
                    key_ids,
                    mode,
                    state,
                    subject,
                    code,
                };
                check.validate()?;
                Self::Check(check)
            }
            Some("get") => {
                if tokens.len() != 4 {
                    return Err(ReleaseError::InvalidControl);
                }
                if !crate::is_hex(tokens[2], 64) {
                    return Err(ReleaseError::InvalidControl);
                }
                let mut sha256 = [0u8; 32];
                hex::decode_to_slice(tokens[2], &mut sha256)
                    .map_err(|_| ReleaseError::InvalidControl)?;
                let offset = parse_canonical_u32(tokens[3])?;
                if offset >= MAX_ARTIFACT_SIZE {
                    return Err(ReleaseError::InvalidControl);
                }
                Self::Get { sha256, offset }
            }
            _ => return Err(ReleaseError::InvalidControl),
        };
        if parsed.encode()?.as_bytes() != body {
            return Err(ReleaseError::InvalidControl);
        }
        Ok(parsed)
    }
}

impl ControlResponse {
    pub fn encode(&self) -> Result<String, ReleaseError> {
        let out = match self {
            Self::None => "au1 none".to_owned(),
            Self::Gone => "au1 gone".to_owned(),
            Self::Busy => "au1 busy".to_owned(),
            Self::Offer(signed) => {
                format!(
                    "au1 offer {} {}",
                    signed.manifest.encode(),
                    hex::encode(signed.signature)
                )
            }
            Self::Data { offset, bytes } => {
                if *offset >= MAX_ARTIFACT_SIZE || bytes.is_empty() || bytes.len() > CHUNK_SIZE {
                    return Err(ReleaseError::InvalidControl);
                }
                format!("au1 data {offset} {}", STANDARD.encode(bytes))
            }
        };
        check_line_budget(out.as_bytes())?;
        Ok(out)
    }

    pub fn decode(body: &[u8]) -> Result<Self, ReleaseError> {
        check_line_budget(body)?;
        let text = std::str::from_utf8(body).map_err(|_| ReleaseError::InvalidControl)?;
        if !text.is_ascii() {
            return Err(ReleaseError::InvalidControl);
        }
        let tokens: Vec<&str> = text.split(' ').collect();
        if tokens.first().copied() != Some("au1") {
            return Err(ReleaseError::InvalidControl);
        }
        let parsed = match tokens.get(1).copied() {
            Some("none") if tokens.len() == 2 => Self::None,
            Some("gone") if tokens.len() == 2 => Self::Gone,
            Some("busy") if tokens.len() == 2 => Self::Busy,
            Some("offer") => {
                if tokens.len() != 9 {
                    return Err(ReleaseError::InvalidControl);
                }
                let manifest_str = tokens[2..8].join(" ");
                let manifest =
                    Manifest::decode(&manifest_str).map_err(|_| ReleaseError::InvalidControl)?;
                let sig_hex = tokens[8];
                if !crate::is_hex(sig_hex, 128) {
                    return Err(ReleaseError::InvalidControl);
                }
                let mut signature = [0u8; 64];
                hex::decode_to_slice(sig_hex, &mut signature)
                    .map_err(|_| ReleaseError::InvalidControl)?;
                Self::Offer(SignedRelease {
                    manifest,
                    signature,
                })
            }
            Some("data") => {
                if tokens.len() != 4 {
                    return Err(ReleaseError::InvalidControl);
                }
                let offset = parse_canonical_u32(tokens[2])?;
                if offset >= MAX_ARTIFACT_SIZE {
                    return Err(ReleaseError::InvalidControl);
                }
                let b64 = tokens[3];
                if b64.len() < 4 || b64.len() > 920 || b64.len() % 4 != 0 {
                    return Err(ReleaseError::InvalidControl);
                }
                let bytes = STANDARD
                    .decode(b64)
                    .map_err(|_| ReleaseError::InvalidControl)?;
                if bytes.is_empty() || bytes.len() > CHUNK_SIZE {
                    return Err(ReleaseError::InvalidControl);
                }
                Self::Data { offset, bytes }
            }
            _ => return Err(ReleaseError::InvalidControl),
        };
        if parsed.encode()?.as_bytes() != body {
            return Err(ReleaseError::InvalidControl);
        }
        Ok(parsed)
    }
}
