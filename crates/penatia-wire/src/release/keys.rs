//! Trusted Ed25519 release signing keys and key identifiers.
//!
//! Production public keys are committed here as `TRUSTED_KEYS` after offline
//! key generation on the publisher host. Private seeds never enter the
//! repository, CI, or container images.

use std::fmt;
use std::str::FromStr;

use ed25519_dalek::VerifyingKey;
use sha2::{Digest, Sha256};

use super::ReleaseError;

/// Maximum number of simultaneously trusted release signing keys (allows
/// clean A+B rotation with room for staged rollovers).
pub const MAX_TRUSTED_KEYS: usize = 4;

/// Built-in Ed25519 public verifying keys trusted for production agent
/// releases. An empty anchor set disables automatic updates and uploads.
///
/// `agent-v1`, key id `394a536d8315b75d`; its seed is on the publisher host only.
pub const TRUSTED_KEYS: &[[u8; 32]] = &[[
    0xa1, 0x43, 0x58, 0xc4, 0x82, 0x28, 0xd3, 0xe8, 0x14, 0x79, 0x6d, 0x91, 0x7f, 0x6e, 0xa8, 0xdf,
    0x18, 0x90, 0xa0, 0x67, 0xb7, 0xbf, 0xf5, 0x81, 0x8d, 0xe8, 0x6b, 0x52, 0xdb, 0x2a, 0x25, 0x25,
]];

/// Short identifier for a verifying key: first 16 lowercase hex characters
/// (8 bytes) of SHA-256 of the 32-byte public key. Used for selection and
/// display; full Ed25519 verification is always performed.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct KeyId([u8; 8]);

impl KeyId {
    pub fn from_verifying_key(key: &VerifyingKey) -> Self {
        Self::from_public_bytes(key.as_bytes())
    }

    pub fn from_public_bytes(bytes: &[u8; 32]) -> Self {
        let digest = Sha256::digest(bytes);
        let mut id = [0u8; 8];
        id.copy_from_slice(&digest[..8]);
        Self(id)
    }

    pub fn as_bytes(&self) -> &[u8; 8] {
        &self.0
    }
}

impl fmt::Display for KeyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl fmt::Debug for KeyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "KeyId({self})")
    }
}

impl FromStr for KeyId {
    type Err = ReleaseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if !crate::is_hex(s, 16) {
            return Err(ReleaseError::InvalidKeyId);
        }
        let mut bytes = [0u8; 8];
        hex::decode_to_slice(s, &mut bytes).map_err(|_| ReleaseError::InvalidKeyId)?;
        Ok(Self(bytes))
    }
}

/// A validated set of up to [`MAX_TRUSTED_KEYS`] distinct Ed25519 verifying keys.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReleaseKeys {
    keys: Vec<(KeyId, VerifyingKey)>,
}

impl ReleaseKeys {
    pub fn empty() -> Self {
        Self { keys: Vec::new() }
    }

    pub fn default_trusted() -> Result<Self, ReleaseError> {
        Self::from_bytes(TRUSTED_KEYS)
    }

    pub fn from_verifying_keys(keys: Vec<VerifyingKey>) -> Result<Self, ReleaseError> {
        if keys.len() > MAX_TRUSTED_KEYS {
            return Err(ReleaseError::TooManyKeys);
        }
        let mut out = Vec::with_capacity(keys.len());
        for key in keys {
            let id = KeyId::from_verifying_key(&key);
            if out.iter().any(|(existing, _)| *existing == id) {
                return Err(ReleaseError::DuplicateKeyId);
            }
            out.push((id, key));
        }
        out.sort_by_key(|(id, _)| *id);
        Ok(Self { keys: out })
    }

    pub fn from_bytes(raw: &[[u8; 32]]) -> Result<Self, ReleaseError> {
        if raw.len() > MAX_TRUSTED_KEYS {
            return Err(ReleaseError::TooManyKeys);
        }
        let mut parsed = Vec::with_capacity(raw.len());
        for bytes in raw {
            let key = VerifyingKey::from_bytes(bytes).map_err(|_| ReleaseError::InvalidKey)?;
            parsed.push(key);
        }
        Self::from_verifying_keys(parsed)
    }

    pub fn from_hex<'a>(hexes: impl IntoIterator<Item = &'a str>) -> Result<Self, ReleaseError> {
        let mut raw = Vec::new();
        for item in hexes {
            if raw.len() >= MAX_TRUSTED_KEYS {
                return Err(ReleaseError::TooManyKeys);
            }
            if !crate::is_hex(item, 64) {
                return Err(ReleaseError::InvalidKey);
            }
            let mut bytes = [0u8; 32];
            hex::decode_to_slice(item, &mut bytes).map_err(|_| ReleaseError::InvalidKey)?;
            raw.push(bytes);
        }
        Self::from_bytes(&raw)
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// Sorted, unique key IDs of all keys in this trust set.
    pub fn key_ids(&self) -> Vec<KeyId> {
        self.keys.iter().map(|(id, _)| *id).collect()
    }

    pub fn iter(&self) -> impl Iterator<Item = (KeyId, &VerifyingKey)> {
        self.keys.iter().map(|(id, key)| (*id, key))
    }

    pub fn contains_id(&self, id: KeyId) -> bool {
        self.keys.iter().any(|(k, _)| *k == id)
    }
}
