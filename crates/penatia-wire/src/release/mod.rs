//! Signed agent release manifests, verification, selection, and `au1` wire codec.

pub mod codec;
pub mod keys;

use std::fmt;
use std::io::Read;
use std::str::FromStr;

use ed25519_dalek::{Signature, Signer, SigningKey};
use sha2::{Digest, Sha256};

pub use codec::{
    CHUNK_SIZE, Check, ControlRequest, ControlResponse, MAX_BODY, Mode, ReasonCode, UpdateState,
};
pub use keys::{KeyId, MAX_TRUSTED_KEYS, ReleaseKeys, TRUSTED_KEYS};

/// Maximum signed agent binary size (32 MiB inclusive).
pub const MAX_ARTIFACT_SIZE: u32 = 33_554_432;
/// Maximum byte length of a `.release` sidecar file.
pub const MAX_SIDECAR_BYTES: usize = 512;
/// Domain separation prefix signed before the canonical `PAR1` manifest bytes.
pub const SIGNING_DOMAIN: &[u8] = b"penatia-agent-release-v1\n";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReleaseError {
    #[error("invalid semantic version")]
    InvalidVersion,
    #[error("unsupported target platform")]
    InvalidTarget,
    #[error("artifact size out of range (1..=33554432)")]
    InvalidSize,
    #[error("invalid manifest format")]
    InvalidManifest,
    #[error("invalid release sidecar")]
    InvalidSidecar,
    #[error("invalid signature encoding")]
    InvalidSignature,
    #[error("invalid key id")]
    InvalidKeyId,
    #[error("invalid verifying key")]
    InvalidKey,
    #[error("too many trusted keys (max 4)")]
    TooManyKeys,
    #[error("duplicate trusted key id")]
    DuplicateKeyId,
    #[error("manifest signature not trusted")]
    Untrusted,
    #[error("artifact size mismatch")]
    SizeMismatch,
    #[error("artifact sha256 mismatch")]
    DigestMismatch,
    #[error("artifact executable header does not match target")]
    InvalidExecutableFormat,
    #[error("invalid control frame")]
    InvalidControl,
    #[error("invalid rollout policy")]
    InvalidPolicy,
    #[error("invalid release stage")]
    InvalidStage,
    #[error("i/o error reading artifact: {0}")]
    Io(String),
}

/// Three-component unsigned semantic version with strict canonical encoding
/// and numeric tuple ordering.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version(pub u32, pub u32, pub u32);

impl Version {
    pub const fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self(major, minor, patch)
    }

    pub const fn major(self) -> u32 {
        self.0
    }

    pub const fn minor(self) -> u32 {
        self.1
    }

    pub const fn patch(self) -> u32 {
        self.2
    }

    pub fn from_i64(major: i64, minor: i64, patch: i64) -> Result<Self, ReleaseError> {
        let major = u32::try_from(major).map_err(|_| ReleaseError::InvalidVersion)?;
        let minor = u32::try_from(minor).map_err(|_| ReleaseError::InvalidVersion)?;
        let patch = u32::try_from(patch).map_err(|_| ReleaseError::InvalidVersion)?;
        Ok(Self(major, minor, patch))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

impl FromStr for Version {
    type Err = ReleaseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut parts = s.split('.');
        let a = parts.next().ok_or(ReleaseError::InvalidVersion)?;
        let b = parts.next().ok_or(ReleaseError::InvalidVersion)?;
        let c = parts.next().ok_or(ReleaseError::InvalidVersion)?;
        if parts.next().is_some() {
            return Err(ReleaseError::InvalidVersion);
        }
        let parse_part = |part: &str| -> Result<u32, ReleaseError> {
            if part.is_empty() || !part.bytes().all(|ch| ch.is_ascii_digit()) {
                return Err(ReleaseError::InvalidVersion);
            }
            if part.len() > 1 && part.starts_with('0') {
                return Err(ReleaseError::InvalidVersion);
            }
            part.parse::<u32>()
                .map_err(|_| ReleaseError::InvalidVersion)
        };
        let v = Self(parse_part(a)?, parse_part(b)?, parse_part(c)?);
        if v.to_string() != s {
            return Err(ReleaseError::InvalidVersion);
        }
        Ok(v)
    }
}

/// Supported automatic-update target platforms.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Target {
    LinuxX86_64,
    LinuxAarch64,
    MacosAarch64,
}

impl Target {
    pub const ALL: [Self; 3] = [Self::LinuxX86_64, Self::LinuxAarch64, Self::MacosAarch64];

    pub const fn os(self) -> &'static str {
        match self {
            Self::LinuxX86_64 | Self::LinuxAarch64 => "linux",
            Self::MacosAarch64 => "macos",
        }
    }

    pub const fn arch(self) -> &'static str {
        match self {
            Self::LinuxX86_64 => "x86_64",
            Self::LinuxAarch64 | Self::MacosAarch64 => "aarch64",
        }
    }

    pub fn from_os_arch(os: &str, arch: &str) -> Result<Self, ReleaseError> {
        match (os, arch) {
            ("linux", "x86_64") => Ok(Self::LinuxX86_64),
            ("linux", "aarch64") => Ok(Self::LinuxAarch64),
            ("macos", "aarch64") => Ok(Self::MacosAarch64),
            _ => Err(ReleaseError::InvalidTarget),
        }
    }

    pub fn current() -> Option<Self> {
        Self::from_os_arch(std::env::consts::OS, std::env::consts::ARCH).ok()
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.os(), self.arch())
    }
}

impl FromStr for Target {
    type Err = ReleaseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (os, arch) = s.split_once('-').ok_or(ReleaseError::InvalidTarget)?;
        Self::from_os_arch(os, arch)
    }
}

/// Canonical release manifest (`PAR1 <version> <os> <arch> <size> <sha256>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub version: Version,
    pub target: Target,
    pub size: u32,
    pub sha256: [u8; 32],
}

impl Manifest {
    pub fn new(
        version: Version,
        target: Target,
        size: u32,
        sha256: [u8; 32],
    ) -> Result<Self, ReleaseError> {
        if size == 0 || size > MAX_ARTIFACT_SIZE {
            return Err(ReleaseError::InvalidSize);
        }
        Ok(Self {
            version,
            target,
            size,
            sha256,
        })
    }

    pub fn encode(&self) -> String {
        format!(
            "PAR1 {} {} {} {} {}",
            self.version,
            self.target.os(),
            self.target.arch(),
            self.size,
            hex::encode(self.sha256)
        )
    }

    pub fn decode(s: &str) -> Result<Self, ReleaseError> {
        if s.is_empty() || !s.is_ascii() || s.contains('\n') || s.contains('\r') {
            return Err(ReleaseError::InvalidManifest);
        }
        let tokens: Vec<&str> = s.split(' ').collect();
        if tokens.len() != 6 || tokens[0] != "PAR1" {
            return Err(ReleaseError::InvalidManifest);
        }
        let version: Version = tokens[1].parse()?;
        let target = Target::from_os_arch(tokens[2], tokens[3])?;
        let size = codec::parse_canonical_u32(tokens[4]).map_err(|_| ReleaseError::InvalidSize)?;
        if size == 0 || size > MAX_ARTIFACT_SIZE {
            return Err(ReleaseError::InvalidSize);
        }
        if !crate::is_hex(tokens[5], 64) {
            return Err(ReleaseError::InvalidManifest);
        }
        let mut sha256 = [0u8; 32];
        hex::decode_to_slice(tokens[5], &mut sha256).map_err(|_| ReleaseError::InvalidManifest)?;
        let manifest = Self {
            version,
            target,
            size,
            sha256,
        };
        if manifest.encode() != s {
            return Err(ReleaseError::InvalidManifest);
        }
        Ok(manifest)
    }

    pub fn signing_payload(&self) -> Vec<u8> {
        let encoded = self.encode();
        let mut payload = Vec::with_capacity(SIGNING_DOMAIN.len() + encoded.len());
        payload.extend_from_slice(SIGNING_DOMAIN);
        payload.extend_from_slice(encoded.as_bytes());
        payload
    }
}

/// A signed release manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedRelease {
    pub manifest: Manifest,
    pub signature: [u8; 64],
}

impl SignedRelease {
    pub fn sign(signing_key: &SigningKey, manifest: Manifest) -> Self {
        let sig = signing_key.sign(&manifest.signing_payload());
        Self {
            manifest,
            signature: sig.to_bytes(),
        }
    }

    pub fn encode_sidecar(&self) -> String {
        format!(
            "{}\n{}\n",
            self.manifest.encode(),
            hex::encode(self.signature)
        )
    }

    pub fn decode_sidecar(bytes: &[u8]) -> Result<Self, ReleaseError> {
        if bytes.is_empty() || bytes.len() > MAX_SIDECAR_BYTES {
            return Err(ReleaseError::InvalidSidecar);
        }
        let text = std::str::from_utf8(bytes).map_err(|_| ReleaseError::InvalidSidecar)?;
        if !text.is_ascii() || text.contains('\r') {
            return Err(ReleaseError::InvalidSidecar);
        }
        let without_trailing = text
            .strip_suffix('\n')
            .ok_or(ReleaseError::InvalidSidecar)?;
        let (manifest_line, sig_line) = without_trailing
            .split_once('\n')
            .ok_or(ReleaseError::InvalidSidecar)?;
        if sig_line.contains('\n') {
            return Err(ReleaseError::InvalidSidecar);
        }
        let manifest = Manifest::decode(manifest_line)?;
        let signature = decode_signature_hex(sig_line)?;
        let signed = Self {
            manifest,
            signature,
        };
        if signed.encode_sidecar().as_bytes() != bytes {
            return Err(ReleaseError::InvalidSidecar);
        }
        Ok(signed)
    }
}

pub fn decode_signature_hex(sig_hex: &str) -> Result<[u8; 64], ReleaseError> {
    if !crate::is_hex(sig_hex, 128) {
        return Err(ReleaseError::InvalidSignature);
    }
    let mut signature = [0u8; 64];
    hex::decode_to_slice(sig_hex, &mut signature).map_err(|_| ReleaseError::InvalidSignature)?;
    Ok(signature)
}

/// Strictly verify a signed release manifest against a set of trusted keys.
/// Returns the matching signer's [`KeyId`].
pub fn verify_manifest(keys: &ReleaseKeys, signed: &SignedRelease) -> Result<KeyId, ReleaseError> {
    if signed.manifest.size == 0 || signed.manifest.size > MAX_ARTIFACT_SIZE {
        return Err(ReleaseError::InvalidSize);
    }
    let signature = Signature::from_bytes(&signed.signature);
    let payload = signed.manifest.signing_payload();
    for (id, key) in keys.iter() {
        if key.verify_strict(&payload, &signature).is_ok() {
            return Ok(id);
        }
    }
    Err(ReleaseError::Untrusted)
}

/// Validate the native executable binary header for `target`.
///
/// - Linux targets require an ELF64 little-endian executable or PIE (`ET_EXEC`
///   or `ET_DYN`) matching machine 62 (`x86_64`) or 183 (`aarch64`).
/// - macOS arm64 requires a thin little-endian 64-bit Mach-O executable
///   (`MH_MAGIC_64`, `CPU_TYPE_ARM64`, `MH_EXECUTE`).
pub fn check_executable_header(target: Target, header: &[u8]) -> Result<(), ReleaseError> {
    match target {
        Target::LinuxX86_64 | Target::LinuxAarch64 => {
            if header.len() < 64 {
                return Err(ReleaseError::InvalidExecutableFormat);
            }
            if &header[0..4] != b"\x7fELF" || header[4] != 2 || header[5] != 1 || header[6] != 1 {
                return Err(ReleaseError::InvalidExecutableFormat);
            }
            let e_type = u16::from_le_bytes([header[16], header[17]]);
            if e_type != 2 && e_type != 3 {
                return Err(ReleaseError::InvalidExecutableFormat);
            }
            let e_machine = u16::from_le_bytes([header[18], header[19]]);
            let expected_machine = match target {
                Target::LinuxX86_64 => 62,
                Target::LinuxAarch64 => 183,
                Target::MacosAarch64 => unreachable!(),
            };
            if e_machine != expected_machine {
                return Err(ReleaseError::InvalidExecutableFormat);
            }
            Ok(())
        }
        Target::MacosAarch64 => {
            if header.len() < 32 {
                return Err(ReleaseError::InvalidExecutableFormat);
            }
            let magic = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
            let cputype = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
            let filetype = u32::from_le_bytes([header[12], header[13], header[14], header[15]]);
            if magic != 0xfeed_facf || cputype != 0x0100_000c || filetype != 2 {
                return Err(ReleaseError::InvalidExecutableFormat);
            }
            Ok(())
        }
    }
}

/// Verify an in-memory artifact against its manifest: exact size, SHA-256,
/// and target executable header.
pub fn verify_artifact(manifest: &Manifest, bytes: &[u8]) -> Result<(), ReleaseError> {
    verify_artifact_reader(manifest, bytes)
}

/// Streaming verification of an artifact reader against its manifest.
pub fn verify_artifact_reader<R: Read>(
    manifest: &Manifest,
    mut reader: R,
) -> Result<(), ReleaseError> {
    if manifest.size == 0 || manifest.size > MAX_ARTIFACT_SIZE {
        return Err(ReleaseError::InvalidSize);
    }
    let expected_len = u64::from(manifest.size);
    let mut hasher = Sha256::new();
    let mut header = [0u8; 64];
    let mut header_len = 0usize;
    let mut total: u64 = 0;
    let mut buf = [0u8; 16 * 1024];

    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| ReleaseError::Io(e.to_string()))?;
        if n == 0 {
            break;
        }
        if header_len < header.len() {
            let take = (header.len() - header_len).min(n);
            header[header_len..header_len + take].copy_from_slice(&buf[..take]);
            header_len += take;
        }
        total = total.saturating_add(n as u64);
        if total > expected_len {
            return Err(ReleaseError::SizeMismatch);
        }
        hasher.update(&buf[..n]);
    }
    if total != expected_len {
        return Err(ReleaseError::SizeMismatch);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    if digest != manifest.sha256 {
        return Err(ReleaseError::DigestMismatch);
    }
    check_executable_header(manifest.target, &header[..header_len])?;
    Ok(())
}

/// Per-enrollment rollout policy configured by an admin on the gateway.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Policy {
    Auto,
    Canary,
    Hold,
}

impl Policy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Canary => "canary",
            Self::Hold => "hold",
        }
    }
}

impl fmt::Display for Policy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Policy {
    type Err = ReleaseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "auto" => Ok(Self::Auto),
            "canary" => Ok(Self::Canary),
            "hold" => Ok(Self::Hold),
            _ => Err(ReleaseError::InvalidPolicy),
        }
    }
}

/// Release lifecycle stage on the gateway.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Stage {
    Draft,
    Canary,
    Active,
    Withdrawn,
}

impl Stage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Canary => "canary",
            Self::Active => "active",
            Self::Withdrawn => "withdrawn",
        }
    }

    pub const fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (Self::Draft, Self::Canary | Self::Active | Self::Withdrawn)
                | (Self::Canary, Self::Active | Self::Withdrawn)
                | (Self::Active, Self::Withdrawn)
        )
    }

    pub const fn can_delete_artifact(self) -> bool {
        matches!(self, Self::Draft | Self::Withdrawn)
    }
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Stage {
    type Err = ReleaseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "draft" => Ok(Self::Draft),
            "canary" => Ok(Self::Canary),
            "active" => Ok(Self::Active),
            "withdrawn" => Ok(Self::Withdrawn),
            _ => Err(ReleaseError::InvalidStage),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub id: i64,
    pub version: Version,
    pub target: Target,
    pub stage: Stage,
    pub key_id: KeyId,
}

/// Pure release selection: choose the highest version strictly above `current`
/// for `target`, allowed by `policy`, and signed by a key in `trusted_ids`.
pub fn select<'a>(
    candidates: &'a [Candidate],
    target: Target,
    current: Version,
    policy: Policy,
    trusted_ids: &[KeyId],
) -> Option<&'a Candidate> {
    if policy == Policy::Hold || trusted_ids.is_empty() {
        return None;
    }
    candidates
        .iter()
        .filter(|c| {
            c.target == target
                && c.version > current
                && trusted_ids.contains(&c.key_id)
                && matches!(
                    (policy, c.stage),
                    (Policy::Auto, Stage::Active) | (Policy::Canary, Stage::Active | Stage::Canary)
                )
        })
        .max_by_key(|c| (c.version, c.id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn valid_header(target: Target) -> Vec<u8> {
        let mut buf = vec![0u8; 64];
        match target {
            Target::LinuxX86_64 => {
                buf[0..4].copy_from_slice(b"\x7fELF");
                buf[4] = 2;
                buf[5] = 1;
                buf[6] = 1;
                buf[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN (PIE)
                buf[18..20].copy_from_slice(&62u16.to_le_bytes());
            }
            Target::LinuxAarch64 => {
                buf[0..4].copy_from_slice(b"\x7fELF");
                buf[4] = 2;
                buf[5] = 1;
                buf[6] = 1;
                buf[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
                buf[18..20].copy_from_slice(&183u16.to_le_bytes());
            }
            Target::MacosAarch64 => {
                buf[0..4].copy_from_slice(&0xfeed_facfu32.to_le_bytes());
                buf[4..8].copy_from_slice(&0x0100_000cu32.to_le_bytes());
                buf[12..16].copy_from_slice(&2u32.to_le_bytes());
            }
        }
        buf
    }

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn arb_version() -> impl Strategy<Value = Version> {
        let boundary = prop_oneof![
            Just(0u32),
            Just(1u32),
            Just(9u32),
            Just(10u32),
            Just(u32::MAX - 1),
            Just(u32::MAX),
            any::<u32>(),
        ];
        (boundary.clone(), boundary.clone(), boundary).prop_map(|(a, b, c)| Version(a, b, c))
    }

    fn arb_target() -> impl Strategy<Value = Target> {
        prop_oneof![
            Just(Target::LinuxX86_64),
            Just(Target::LinuxAarch64),
            Just(Target::MacosAarch64),
        ]
    }

    fn arb_policy() -> impl Strategy<Value = Policy> {
        prop_oneof![Just(Policy::Auto), Just(Policy::Canary), Just(Policy::Hold)]
    }

    fn arb_stage() -> impl Strategy<Value = Stage> {
        prop_oneof![
            Just(Stage::Draft),
            Just(Stage::Canary),
            Just(Stage::Active),
            Just(Stage::Withdrawn),
        ]
    }

    proptest! {
        #[test]
        fn version_roundtrip_and_order_match_u32_tuple(
            a in arb_version(),
            b in arb_version(),
            c in arb_version(),
        ) {
            let s = a.to_string();
            prop_assert_eq!(s.parse::<Version>().unwrap(), a);
            let ta = (a.0, a.1, a.2);
            let tb = (b.0, b.1, b.2);
            prop_assert_eq!(a.cmp(&b), ta.cmp(&tb));
            // Trichotomy & antisymmetry
            prop_assert_eq!(a < b, b > a);
            prop_assert_eq!(a == b, !(a < b) && !(a > b));
            // Transitivity
            if a <= b && b <= c {
                prop_assert!(a <= c);
            }
        }
    }

    #[test]
    fn version_rejects_malformed_inputs() {
        for bad in [
            "",
            "0.1",
            "0.1.2.3",
            "01.2.3",
            "1.02.3",
            "1.2.03",
            "+1.2.3",
            "-1.2.3",
            "1.2.3-rc1",
            "1.2.3+meta",
            "v1.2.3",
            " 1.2.3",
            "1.2.3 ",
            "1.2.3\n",
            "4294967296.0.0",
            "0.4294967296.0",
            "0.0.4294967296",
            "1..2",
            ".1.2",
            "1.2.",
        ] {
            assert!(bad.parse::<Version>().is_err(), "should reject {bad:?}");
        }
        assert_eq!("0.0.0".parse::<Version>().unwrap(), Version(0, 0, 0));
        assert_eq!(
            "4294967295.4294967295.4294967295"
                .parse::<Version>()
                .unwrap(),
            Version(u32::MAX, u32::MAX, u32::MAX)
        );
    }

    #[test]
    fn manifest_roundtrips_and_mutations_never_verify() {
        // Fixed external known-answer vector independently derived via OpenSSL/Node crypto
        // for disposable seed [0x42; 32] and domain "penatia-agent-release-v1\n".
        const KNOWN_PUB_HEX: &str =
            "2152f8d19b791d24453242e15f2eab6cb7cffa7b6a5ed30097960e069881db12";
        const KNOWN_KEY_ID: &str = "3097e2dee2cb4a34";
        const KNOWN_DIGEST: &str =
            "d58548872dbb5a72d6a518237a170b8173e6a91212356f7d9b249cbf591dc713";
        const KNOWN_MANIFEST: &str = "PAR1 0.2.1 linux x86_64 64 d58548872dbb5a72d6a518237a170b8173e6a91212356f7d9b249cbf591dc713";
        const KNOWN_SIG_HEX: &str = "d67e7f5cff212dae9c15e468a524de1d233b7ed4112653fc0bbf5503c8761fca584e0c2151bb712745144a9dc17ff5fb870ff610ec6942d1cd10f1047bbd4801";

        let signing = key(0x42);
        let pub_bytes = signing.verifying_key().to_bytes();
        assert_eq!(hex::encode(pub_bytes), KNOWN_PUB_HEX);
        let keys = ReleaseKeys::from_hex([KNOWN_PUB_HEX]).unwrap();
        let expected_key_id = KeyId::from_public_bytes(&pub_bytes);
        assert_eq!(expected_key_id.to_string(), KNOWN_KEY_ID);

        let artifact = valid_header(Target::LinuxX86_64);
        let digest: [u8; 32] = Sha256::digest(&artifact).into();
        assert_eq!(hex::encode(digest), KNOWN_DIGEST);
        let manifest = Manifest::new(
            Version(0, 2, 1),
            Target::LinuxX86_64,
            artifact.len() as u32,
            digest,
        )
        .unwrap();
        let signed = SignedRelease::sign(&signing, manifest.clone());
        assert_eq!(verify_manifest(&keys, &signed), Ok(expected_key_id));
        assert_eq!(verify_artifact(&signed.manifest, &artifact), Ok(()));

        // Known-answer check on canonical manifest string, exact signature, and sidecar roundtrip.
        let encoded = manifest.encode();
        assert_eq!(encoded, KNOWN_MANIFEST);
        assert_eq!(Manifest::decode(&encoded).unwrap(), manifest);
        let sig_hex = hex::encode(signed.signature);
        assert_eq!(sig_hex, KNOWN_SIG_HEX);
        let sidecar = signed.encode_sidecar();
        assert_eq!(sidecar, format!("{KNOWN_MANIFEST}\n{KNOWN_SIG_HEX}\n"));
        assert_eq!(
            SignedRelease::decode_sidecar(sidecar.as_bytes()).unwrap(),
            signed
        );

        // Exhaustively flip every single byte of manifest string, signature, and artifact.
        let manifest_bytes = encoded.as_bytes();
        for i in 0..manifest_bytes.len() {
            let mut mutated = manifest_bytes.to_vec();
            mutated[i] ^= 0x01;
            if let Ok(s) = std::str::from_utf8(&mutated)
                && let Ok(m) = Manifest::decode(s)
            {
                let candidate = SignedRelease {
                    manifest: m,
                    signature: signed.signature,
                };
                assert!(verify_manifest(&keys, &candidate).is_err());
            }
        }
        for i in 0..64 {
            let mut bad_sig = signed.signature;
            bad_sig[i] ^= 0x80;
            let candidate = SignedRelease {
                manifest: manifest.clone(),
                signature: bad_sig,
            };
            assert!(verify_manifest(&keys, &candidate).is_err());
        }
        for i in 0..artifact.len() {
            let mut bad_art = artifact.clone();
            bad_art[i] ^= 0x01;
            assert_eq!(
                verify_artifact(&manifest, &bad_art),
                Err(ReleaseError::DigestMismatch)
            );
        }

        // Wrong key, empty keys, no domain prefix, plugin-style raw artifact signature.
        let wrong_keys = ReleaseKeys::from_bytes(&[key(0x99).verifying_key().to_bytes()]).unwrap();
        assert_eq!(
            verify_manifest(&wrong_keys, &signed),
            Err(ReleaseError::Untrusted)
        );
        assert_eq!(
            verify_manifest(&ReleaseKeys::empty(), &signed),
            Err(ReleaseError::Untrusted)
        );
        let no_prefix = SignedRelease {
            manifest: manifest.clone(),
            signature: signing.sign(encoded.as_bytes()).to_bytes(),
        };
        assert_eq!(
            verify_manifest(&keys, &no_prefix),
            Err(ReleaseError::Untrusted)
        );
        let raw_artifact_sig = SignedRelease {
            manifest: manifest.clone(),
            signature: signing.sign(&artifact).to_bytes(),
        };
        assert_eq!(
            verify_manifest(&keys, &raw_artifact_sig),
            Err(ReleaseError::Untrusted)
        );

        // Truncated / extended artifact, size bounds, wrong target header.
        assert_eq!(
            verify_artifact(&manifest, &artifact[..artifact.len() - 1]),
            Err(ReleaseError::SizeMismatch)
        );
        let mut extended = artifact.clone();
        extended.push(0);
        assert_eq!(
            verify_artifact(&manifest, &extended),
            Err(ReleaseError::SizeMismatch)
        );
        assert!(Manifest::new(Version(0, 2, 1), Target::LinuxX86_64, 0, digest).is_err());
        assert!(
            Manifest::new(
                Version(0, 2, 1),
                Target::LinuxX86_64,
                MAX_ARTIFACT_SIZE + 1,
                digest
            )
            .is_err()
        );
        let wrong_target = Manifest::new(
            Version(0, 2, 1),
            Target::LinuxAarch64,
            artifact.len() as u32,
            digest,
        )
        .unwrap();
        assert_eq!(
            verify_artifact(&wrong_target, &artifact),
            Err(ReleaseError::InvalidExecutableFormat)
        );
        // Valid headers for all three targets verify cleanly.
        for target in Target::ALL {
            let bytes = valid_header(target);
            let m = Manifest::new(
                Version(0, 2, 1),
                target,
                bytes.len() as u32,
                Sha256::digest(&bytes).into(),
            )
            .unwrap();
            assert_eq!(verify_artifact(&m, &bytes), Ok(()));
        }
        // Reject fat/universal Mach-O header.
        let mut fat = vec![0u8; 64];
        fat[0..4].copy_from_slice(&0xcafe_babeu32.to_be_bytes());
        assert_eq!(
            check_executable_header(Target::MacosAarch64, &fat),
            Err(ReleaseError::InvalidExecutableFormat)
        );
        // Malformed sidecars.
        assert!(SignedRelease::decode_sidecar(b"").is_err());
        assert!(SignedRelease::decode_sidecar(sidecar.trim_end().as_bytes()).is_err());
        assert!(SignedRelease::decode_sidecar(sidecar.replace('\n', "\r\n").as_bytes()).is_err());
        assert!(SignedRelease::decode_sidecar(sidecar.to_uppercase().as_bytes()).is_err());
    }

    proptest! {
        #[test]
        fn manifest_random_mutations_fail(
            version in arb_version(),
            target in arb_target(),
            payload in proptest::collection::vec(any::<u8>(), 0..256),
            seed in any::<[u8; 32]>(),
            flip_pos in any::<usize>(),
            flip_byte in 1u8..=255u8,
        ) {
            let mut artifact = valid_header(target);
            artifact.extend_from_slice(&payload);
            let signing = SigningKey::from_bytes(&seed);
            let keys = ReleaseKeys::from_verifying_keys(vec![signing.verifying_key()]).unwrap();
            let digest: [u8; 32] = Sha256::digest(&artifact).into();
            let manifest = Manifest::new(version, target, artifact.len() as u32, digest).unwrap();
            let signed = SignedRelease::sign(&signing, manifest.clone());
            prop_assert!(verify_manifest(&keys, &signed).is_ok());
            prop_assert!(verify_artifact(&manifest, &artifact).is_ok());

            let mut mutated_art = artifact.clone();
            let idx = flip_pos % mutated_art.len();
            mutated_art[idx] ^= flip_byte;
            prop_assert!(verify_artifact(&manifest, &mutated_art).is_err());

            let mut mutated_sig = signed.signature;
            mutated_sig[flip_pos % 64] ^= flip_byte;
            let bad_signed = SignedRelease { manifest: manifest.clone(), signature: mutated_sig };
            prop_assert!(verify_manifest(&keys, &bad_signed).is_err());

            // Arbitrary canonical manifest field mutations never verify under the original signature.
            let mut m_bytes = manifest.encode().into_bytes();
            let m_idx = flip_pos % m_bytes.len();
            m_bytes[m_idx] ^= flip_byte;
            if let Ok(s) = std::str::from_utf8(&m_bytes)
                && let Ok(mutated_m) = Manifest::decode(s)
            {
                let bad_m = SignedRelease {
                    manifest: mutated_m,
                    signature: signed.signature,
                };
                prop_assert!(verify_manifest(&keys, &bad_m).is_err());
            }
        }

        #[test]
        fn selection_equals_independent_maximum(
            current in arb_version(),
            target in arb_target(),
            policy in arb_policy(),
            trusted_mask in 0u8..16u8,
            raw in proptest::collection::vec(
                (1i64..1000, arb_version(), arb_target(), arb_stage(), 0usize..4usize),
                0..40,
            ),
        ) {
            let all_ids: Vec<KeyId> = (1u8..=4)
                .map(|s| KeyId::from_verifying_key(&key(s).verifying_key()))
                .collect();
            let trusted: Vec<KeyId> = all_ids
                .iter()
                .enumerate()
                .filter(|(i, _)| (trusted_mask & (1 << i)) != 0)
                .map(|(_, id)| *id)
                .collect();
            let candidates: Vec<Candidate> = raw
                .into_iter()
                .map(|(id, version, t, stage, ki)| Candidate {
                    id,
                    version,
                    target: t,
                    stage,
                    key_id: all_ids[ki],
                })
                .collect();

            // Independent filter-and-max oracle.
            let mut eligible: Vec<&Candidate> = Vec::new();
            for c in &candidates {
                let stage_ok = match policy {
                    Policy::Hold => false,
                    Policy::Auto => c.stage == Stage::Active,
                    Policy::Canary => matches!(c.stage, Stage::Active | Stage::Canary),
                };
                if stage_ok
                    && c.target == target
                    && c.version > current
                    && trusted.contains(&c.key_id)
                {
                    eligible.push(c);
                }
            }
            eligible.sort_by_key(|c| (c.version, c.id));
            let expected = eligible.last().copied();
            let expected_id = expected.map(|c| c.id);
            prop_assert_eq!(select(&candidates, target, current, policy, &trusted), expected);

            // Permutation invariance + inserting ineligible rows never changes selection.
            let mut reversed = candidates.clone();
            reversed.reverse();
            prop_assert_eq!(
                select(&reversed, target, current, policy, &trusted).map(|c| c.id),
                expected_id
            );
            let mut with_ineligible = candidates;
            let wrong_target = match target {
                Target::LinuxX86_64 => Target::LinuxAarch64,
                _ => Target::LinuxX86_64,
            };
            with_ineligible.push(Candidate {
                id: 9001,
                version: Version(u32::MAX, u32::MAX, u32::MAX),
                target,
                stage: Stage::Draft,
                key_id: all_ids[0],
            });
            with_ineligible.push(Candidate {
                id: 9002,
                version: Version(u32::MAX, u32::MAX, u32::MAX),
                target,
                stage: Stage::Withdrawn,
                key_id: all_ids[0],
            });
            with_ineligible.push(Candidate {
                id: 9003,
                version: Version(u32::MAX, u32::MAX, u32::MAX),
                target: wrong_target,
                stage: Stage::Active,
                key_id: all_ids[0],
            });
            with_ineligible.push(Candidate {
                id: 9004,
                version: current,
                target,
                stage: Stage::Active,
                key_id: all_ids[0],
            });
            prop_assert_eq!(
                select(&with_ineligible, target, current, policy, &trusted).map(|c| c.id),
                expected_id
            );
        }
    }

    #[test]
    fn selection_supports_offline_key_rotation_bridge() {
        let key_a = KeyId::from_verifying_key(&key(1).verifying_key());
        let key_b = KeyId::from_verifying_key(&key(2).verifying_key());
        let catalog = vec![
            Candidate {
                id: 1,
                version: Version(0, 2, 0),
                target: Target::LinuxX86_64,
                stage: Stage::Active,
                key_id: key_a,
            },
            Candidate {
                id: 2,
                version: Version(0, 3, 0), // A-signed bridge embedding A+B
                target: Target::LinuxX86_64,
                stage: Stage::Active,
                key_id: key_a,
            },
            Candidate {
                id: 3,
                version: Version(0, 4, 0), // B-signed newer release
                target: Target::LinuxX86_64,
                stage: Stage::Active,
                key_id: key_b,
            },
        ];
        // A-only client selects the 0.3.0 bridge, skipping 0.4.0 until upgraded.
        let pick_a = select(
            &catalog,
            Target::LinuxX86_64,
            Version(0, 2, 0),
            Policy::Auto,
            &[key_a],
        );
        assert_eq!(pick_a.map(|c| c.version), Some(Version(0, 3, 0)));
        // A+B bridge client selects 0.4.0.
        let pick_ab = select(
            &catalog,
            Target::LinuxX86_64,
            Version(0, 3, 0),
            Policy::Auto,
            &[key_a, key_b],
        );
        assert_eq!(pick_ab.map(|c| c.version), Some(Version(0, 4, 0)));
    }

    proptest! {
        #[test]
        fn au1_roundtrip_and_framed_size_never_exceeds_1024(
            version in arb_version(),
            target in arb_target(),
            offset in 0u32..MAX_ARTIFACT_SIZE,
            chunk in proptest::collection::vec(any::<u8>(), 1..=CHUNK_SIZE),
            sha256 in any::<[u8; 32]>(),
            sig in proptest::collection::vec(any::<u8>(), 64..=64),
            garbage in proptest::collection::vec(any::<u8>(), 0..1200),
        ) {
            // Check request (max 4 keys)
            let mut key_ids: Vec<KeyId> = (1u8..=4)
                .map(|s| KeyId::from_verifying_key(&key(s).verifying_key()))
                .collect();
            key_ids.sort();
            let check = ControlRequest::Check(Check {
                version,
                target,
                key_ids,
                mode: Mode::Manual,
                state: UpdateState::Downloading,
                subject: Some(Version(u32::MAX, u32::MAX, u32::MAX)),
                code: Some(ReasonCode::Unsupported),
            });
            let enc_check = check.encode().unwrap();
            prop_assert!(enc_check.len() <= MAX_BODY);
            prop_assert!(enc_check.len() + 66 <= crate::MAX_LINE);
            prop_assert_eq!(ControlRequest::decode(enc_check.as_bytes()).unwrap(), check);

            // Get request
            let get = ControlRequest::Get { sha256, offset };
            let enc_get = get.encode().unwrap();
            prop_assert!(enc_get.len() <= MAX_BODY);
            prop_assert!(enc_get.len() + 66 <= crate::MAX_LINE);
            prop_assert_eq!(ControlRequest::decode(enc_get.as_bytes()).unwrap(), get);

            // Offer response
            let mut signature = [0u8; 64];
            signature.copy_from_slice(&sig);
            let offer = ControlResponse::Offer(SignedRelease {
                manifest: Manifest::new(version, target, MAX_ARTIFACT_SIZE, sha256).unwrap(),
                signature,
            });
            let enc_offer = offer.encode().unwrap();
            prop_assert!(enc_offer.len() <= MAX_BODY);
            prop_assert!(enc_offer.len() + 66 <= crate::MAX_LINE);
            prop_assert_eq!(ControlResponse::decode(enc_offer.as_bytes()).unwrap(), offer);

            // Data response
            let data = ControlResponse::Data { offset, bytes: chunk };
            let enc_data = data.encode().unwrap();
            prop_assert!(enc_data.len() <= MAX_BODY);
            prop_assert!(enc_data.len() + 66 <= crate::MAX_LINE);
            prop_assert_eq!(ControlResponse::decode(enc_data.as_bytes()).unwrap(), data);

            // Simple replies
            for resp in [ControlResponse::None, ControlResponse::Gone, ControlResponse::Busy] {
                let enc = resp.encode().unwrap();
                prop_assert!(enc.len() + 66 <= crate::MAX_LINE);
                prop_assert_eq!(ControlResponse::decode(enc.as_bytes()).unwrap(), resp);
            }

            // Arbitrary byte strings never panic
            let _ = ControlRequest::decode(&garbage);
            let _ = ControlResponse::decode(&garbage);
        }
    }

    #[test]
    fn au1_rejects_malformed_controls() {
        for bad_req in [
            "au1",
            "au1 unknown",
            "au1 check 0.2.0 linux x86_64 - auto idle - -\r",
            "au1 check  0.2.0 linux x86_64 - auto idle - -",
            "au1 check 0.2.0 linux x86_64 - auto idle 0.2.1 -",
            "au1 check 0.2.0 linux x86_64 - auto downloading - -",
            "au1 check 0.2.0 linux x86_64 - auto failed 0.2.1 -",
            "au1 check 0.2.0 linux x86_64 - auto rolled-back - probation",
            "au1 check 0.2.0 linux x86_64 - auto idle - io",
            "au1 check 0.2.0 windows x86_64 - auto idle - -",
            "au1 check 0.2.0 linux x86_64 - auto idle - - extra",
            &format!("au1 get {} 01", "a".repeat(64)),
            &format!("au1 get {} 33554432", "a".repeat(64)),
            &format!("au1 get {} 0", "A".repeat(64)),
        ] {
            assert!(
                ControlRequest::decode(bad_req.as_bytes()).is_err(),
                "should reject request {bad_req:?}"
            );
        }
        // Unsorted or duplicate key ids rejected.
        let k1 = KeyId::from_verifying_key(&key(1).verifying_key());
        let k2 = KeyId::from_verifying_key(&key(2).verifying_key());
        let (lo, hi) = if k1 < k2 { (k1, k2) } else { (k2, k1) };
        let unsorted = format!("au1 check 0.2.0 linux x86_64 {hi},{lo} auto idle - -");
        assert!(ControlRequest::decode(unsorted.as_bytes()).is_err());
        let dup = format!("au1 check 0.2.0 linux x86_64 {lo},{lo} auto idle - -");
        assert!(ControlRequest::decode(dup.as_bytes()).is_err());

        // Malformed responses: noncanonical base64, bad padding, oversize, extra fields.
        for bad_resp in [
            "au1 none extra",
            "au1 busy ",
            "au1 data 0 ",
            "au1 data 01 AAAA",
            "au1 data 33554432 AAAA",
            "au1 data 0 AA",   // unpadded
            "au1 data 0 AB==", // non-zero trailing pad bits
        ] {
            assert!(
                ControlResponse::decode(bad_resp.as_bytes()).is_err(),
                "should reject response {bad_resp:?}"
            );
        }

        // Explicit worst-case wire boundary combinations fit cleanly under 958 / 1024 bytes.
        let mut four_keys: Vec<KeyId> = (1u8..=4)
            .map(|s| KeyId::from_verifying_key(&key(s).verifying_key()))
            .collect();
        four_keys.sort();
        let max_ver = Version(u32::MAX, u32::MAX, u32::MAX);
        let max_check = ControlRequest::Check(Check {
            version: max_ver,
            target: Target::LinuxAarch64,
            key_ids: four_keys,
            mode: Mode::Manual,
            state: UpdateState::RolledBack,
            subject: Some(max_ver),
            code: Some(ReasonCode::Unsupported),
        });
        let enc_max_check = max_check.encode().unwrap();
        assert!(enc_max_check.len() <= MAX_BODY);
        assert!(enc_max_check.len() + 66 <= crate::MAX_LINE);
        assert_eq!(
            ControlRequest::decode(enc_max_check.as_bytes()).unwrap(),
            max_check
        );

        let max_data = ControlResponse::Data {
            offset: MAX_ARTIFACT_SIZE - 1,
            bytes: vec![0xab; CHUNK_SIZE],
        };
        let enc_max_data = max_data.encode().unwrap();
        assert_eq!(enc_max_data.len(), 938);
        assert!(enc_max_data.len() <= MAX_BODY);
        assert!(enc_max_data.len() + 66 <= crate::MAX_LINE);
        assert_eq!(
            ControlResponse::decode(enc_max_data.as_bytes()).unwrap(),
            max_data
        );
    }
}
