//! Fixture manifest helper (Contract §8.1).
//!
//! Shared between golden generation (when `UPDATE_INSIGHTS_GOLDENS=1`) and
//! golden verification in `insights_http.rs`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestRequest {
    pub content_type: Option<String>,
    pub body: Option<serde_json::Value>,
    pub body_file: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub overlay: String,
    pub role: String,
    pub method: String,
    pub path: String,
    pub query: String,
    pub step: String,
    pub request: ManifestRequest,
    pub status: u16,
    pub file: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub version: u32,
    pub entries: Vec<ManifestEntry>,
}

/// Percent-encode per RFC 3986 unreserved (`A-Z a-z 0-9 - . _ ~`) with
/// upper-case hex for every other UTF-8 byte (Contract §8.1).
pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(*b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// Canonical query string: percent-encode each key and value, sort by encoded
/// key then encoded value in byte order, join as `k=v` with `&`.
pub fn canonical_query(pairs: &[(&str, &str)]) -> String {
    let mut encoded: Vec<(String, String)> = pairs
        .iter()
        .map(|(k, v)| (percent_encode(k), percent_encode(v)))
        .collect();
    encoded.sort();
    encoded
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// Compute the 64-hex SHA-256 + `.json` file name for the six-field key.
pub fn entry_file_name(
    overlay: &str,
    role: &str,
    method: &str,
    path: &str,
    query: &str,
    step: &str,
) -> String {
    let input = format!("{overlay}\n{role}\n{method}\n{path}\n{query}\n{step}");
    let digest = Sha256::digest(input.as_bytes());
    format!("{}.json", hex::encode(digest))
}

pub fn golden_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/insights")
}

/// Verify the three check values pinned in Contract §8.1.
pub fn assert_check_values() {
    assert_eq!(
        entry_file_name(
            "base",
            "owner",
            "GET",
            "/api/v1/insights/spending/work",
            &canonical_query(&[("range", "mtd"), ("fixed", "1")]),
            "",
        ),
        "07e65c0b20112cf3953818f11c3fd72486918b1a00f1c10155da66490139f23f.json"
    );
    assert_eq!(
        entry_file_name(
            "move-nas",
            "admin",
            "POST",
            "/api/v1/locations",
            "",
            "move-nas/001",
        ),
        "c0e25e495ed210d39e042d4353e18ed1c47538a85b306021480a6d736642386c.json"
    );
    assert_eq!(
        entry_file_name(
            "move-nas",
            "admin",
            "POST",
            "/api/v1/locations",
            "",
            "move-nas/003",
        ),
        "3b6fe8f7f8ee8b96057583726d882d0c5105d282123d466d34e0aabdfdb91077.json"
    );
}

impl Manifest {
    pub fn load(root: &Path) -> Self {
        let raw =
            std::fs::read_to_string(root.join("manifest.json")).expect("manifest.json must exist");
        let manifest: Self = serde_json::from_str(&raw).expect("valid manifest.json");
        manifest.validate_unique();
        manifest
    }

    pub fn sort_and_validate(&mut self) {
        self.entries.sort_by(|a, b| {
            (
                a.overlay.as_str(),
                a.role.as_str(),
                a.path.as_str(),
                a.query.as_str(),
                a.method.as_str(),
                a.step.as_str(),
            )
                .cmp(&(
                    b.overlay.as_str(),
                    b.role.as_str(),
                    b.path.as_str(),
                    b.query.as_str(),
                    b.method.as_str(),
                    b.step.as_str(),
                ))
        });
        self.validate_unique();
    }

    pub fn validate_unique(&self) {
        assert_eq!(self.version, 1, "manifest version must be 1");
        let mut keys = BTreeSet::new();
        let mut files = BTreeSet::new();
        for e in &self.entries {
            let expected_file =
                entry_file_name(&e.overlay, &e.role, &e.method, &e.path, &e.query, &e.step);
            assert_eq!(e.file, expected_file, "manifest file digest mismatch");
            let key = (
                e.overlay.as_str(),
                e.role.as_str(),
                e.method.as_str(),
                e.path.as_str(),
                e.query.as_str(),
                e.step.as_str(),
            );
            assert!(keys.insert(key), "duplicate manifest key: {key:?}");
            assert!(
                files.insert(e.file.as_str()),
                "duplicate manifest file: {}",
                e.file
            );
        }
    }

    pub fn find(
        &self,
        overlay: &str,
        role: &str,
        method: &str,
        path: &str,
        query: &str,
        step: &str,
    ) -> &ManifestEntry {
        self.entries
            .iter()
            .find(|e| {
                e.overlay == overlay
                    && e.role == role
                    && e.method == method
                    && e.path == path
                    && e.query == query
                    && e.step == step
            })
            .unwrap_or_else(|| {
                panic!(
                    "missing manifest entry for ({overlay}, {role}, {method}, {path}, {query}, {step})"
                )
            })
    }
}
