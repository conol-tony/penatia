//! Install-time checks on a plugin artifact (DR-0011).
//!
//! What is distributed is a signed `.wasm` component plus its manifest. The
//! host compiles it itself. A precompiled `.cwasm` is native code tied to one
//! Wasmtime build; loading one is an unsafe API and would void the sandbox, so
//! this crate never calls a deserialize function and refuses anything that is
//! not a WebAssembly component.
//!
//! The signature is Ed25519 over the component bytes. Whether it should also
//! cover the manifest, and where trusted keys come from, is not settled in the
//! design.

use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest, Sha256};

use crate::manifest::Manifest;

/// `\0asm`, then the binary version: `0d 00 01 00` is the component layer.
const WASM_MAGIC: &[u8; 4] = b"\0asm";
const COMPONENT_LAYER: &[u8; 4] = &[0x0d, 0x00, 0x01, 0x00];

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ArtifactError {
    #[error("not WebAssembly (precompiled or native artifacts are never accepted)")]
    NotWasm,
    #[error("a core WebAssembly module, not a component")]
    NotAComponent,
    #[error("the manifest carries no sha256")]
    MissingDigest,
    #[error("sha256 mismatch: manifest says {expected}, the component is {actual}")]
    DigestMismatch { expected: String, actual: String },
    #[error("the signature is malformed")]
    MalformedSignature,
    #[error("no trusted key signed this component")]
    Untrusted,
}

/// The public keys an owner trusts to sign plugins.
#[derive(Clone, Debug, Default)]
pub struct TrustedKeys(Vec<VerifyingKey>);

impl TrustedKeys {
    pub fn new(keys: Vec<VerifyingKey>) -> Self {
        Self(keys)
    }

    /// From raw 32-byte public keys; `None` if one is not a valid key.
    pub fn from_bytes(keys: &[[u8; 32]]) -> Option<Self> {
        keys.iter()
            .map(|key| VerifyingKey::from_bytes(key).ok())
            .collect::<Option<_>>()
            .map(Self)
    }
}

/// Is this a WebAssembly component? Cheap structural check; Wasmtime validates
/// the rest when it compiles.
pub fn check_format(bytes: &[u8]) -> Result<(), ArtifactError> {
    if bytes.len() < 8 || &bytes[..4] != WASM_MAGIC {
        return Err(ArtifactError::NotWasm);
    }
    if &bytes[4..8] != COMPONENT_LAYER {
        return Err(ArtifactError::NotAComponent);
    }
    Ok(())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Everything that must hold before a component is installed: it is a
/// component, it is the one the manifest names, and a trusted key signed it.
pub fn verify(
    wasm: &[u8],
    manifest: &Manifest,
    signature: &[u8],
    trusted: &TrustedKeys,
) -> Result<(), ArtifactError> {
    check_format(wasm)?;
    let expected = manifest
        .plugin
        .sha256
        .as_deref()
        .ok_or(ArtifactError::MissingDigest)?;
    let actual = sha256_hex(wasm);
    if !expected.eq_ignore_ascii_case(&actual) {
        return Err(ArtifactError::DigestMismatch {
            expected: expected.to_owned(),
            actual,
        });
    }
    let signature =
        Signature::from_slice(signature).map_err(|_| ArtifactError::MalformedSignature)?;
    if trusted
        .0
        .iter()
        .any(|key| key.verify_strict(wasm, &signature).is_ok())
    {
        Ok(())
    } else {
        Err(ArtifactError::Untrusted)
    }
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::{Signer, SigningKey};

    use super::*;

    /// The smallest thing with a component header; `verify` only looks at the
    /// header, the digest and the signature.
    fn component() -> Vec<u8> {
        let mut bytes = b"\0asm".to_vec();
        bytes.extend_from_slice(COMPONENT_LAYER);
        bytes.extend_from_slice(b"payload");
        bytes
    }

    fn manifest_for(wasm: &[u8]) -> Manifest {
        Manifest::parse(&format!(
            "[plugin]\nid = \"a.b\"\nversion = \"1\"\nwasm = \"a.wasm\"\nsha256 = \"{}\"\n",
            sha256_hex(wasm)
        ))
        .unwrap()
    }

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    #[test]
    fn a_signed_component_verifies() {
        let wasm = component();
        let signer = key(1);
        let trusted = TrustedKeys::new(vec![key(9).verifying_key(), signer.verifying_key()]);
        let signature = signer.sign(&wasm).to_bytes();
        assert_eq!(
            verify(&wasm, &manifest_for(&wasm), &signature, &trusted),
            Ok(())
        );
    }

    #[test]
    fn tampering_an_unknown_signer_or_a_bad_signature_is_refused() {
        let wasm = component();
        let manifest = manifest_for(&wasm);
        let signer = key(1);
        let trusted = TrustedKeys::new(vec![signer.verifying_key()]);
        let signature = signer.sign(&wasm).to_bytes();

        let mut tampered = wasm.clone();
        tampered.push(0);
        assert!(matches!(
            verify(&tampered, &manifest, &signature, &trusted),
            Err(ArtifactError::DigestMismatch { .. })
        ));
        // Even with a matching digest, the signature no longer fits.
        assert_eq!(
            verify(&tampered, &manifest_for(&tampered), &signature, &trusted),
            Err(ArtifactError::Untrusted)
        );

        let stranger = key(2).sign(&wasm).to_bytes();
        assert_eq!(
            verify(&wasm, &manifest, &stranger, &trusted),
            Err(ArtifactError::Untrusted)
        );
        assert_eq!(
            verify(&wasm, &manifest, &signature, &TrustedKeys::default()),
            Err(ArtifactError::Untrusted)
        );
        assert_eq!(
            verify(&wasm, &manifest, &signature[..10], &trusted),
            Err(ArtifactError::MalformedSignature)
        );

        let mut unpinned = manifest;
        unpinned.plugin.sha256 = None;
        assert_eq!(
            verify(&wasm, &unpinned, &signature, &trusted),
            Err(ArtifactError::MissingDigest)
        );
    }

    #[test]
    fn native_code_and_core_modules_are_not_components() {
        // A precompiled .cwasm is an ELF image.
        assert_eq!(
            check_format(b"\x7fELF\x02\x01\x01\x00rest"),
            Err(ArtifactError::NotWasm)
        );
        assert_eq!(check_format(b""), Err(ArtifactError::NotWasm));
        assert_eq!(
            check_format(b"\0asm\x01\0\0\0"),
            Err(ArtifactError::NotAComponent)
        );
        assert_eq!(check_format(&component()), Ok(()));
    }
}
