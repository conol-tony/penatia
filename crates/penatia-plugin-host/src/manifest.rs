//! The plugin manifest (RFC 0003 §7).
//!
//! The RFC sketches it in YAML; this is the same shape in TOML, which the
//! workspace already parses. The format is not settled.

use serde::Deserialize;

/// Hard caps from the resource budget and RFC 0003 §4.
pub const MAX_MEMORY_MB: u32 = 64;
pub const MAX_DEADLINE_MS: u32 = 1000;

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub plugin: PluginInfo,
    #[serde(default)]
    pub permissions: Permissions,
    #[serde(default)]
    pub provides: Provides,
    /// Canonical capability id → display name and supported enum values.
    #[serde(default)]
    pub capabilities: std::collections::HashMap<String, penatia_core::model::CapabilityInfo>,
    #[serde(default)]
    pub limits: Limits,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PluginInfo {
    pub id: String,
    pub version: String,
    /// File name of the component, next to the manifest.
    pub wasm: String,
    /// Hex SHA-256 of the component; written when the plugin is packaged.
    pub sha256: Option<String>,
}

/// What the plugin may reach. Everything is denied unless listed.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Permissions {
    /// Serial device paths, exact match.
    pub serial: Vec<String>,
    /// `host:port` endpoints, exact match.
    pub net: Vec<String>,
    pub kv: bool,
    /// Secret slot names.
    pub secrets: Vec<String>,
    pub stream: bool,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Provides {
    pub clusters: Vec<u32>,
    /// Extension capability patterns, e.g. `x.daikin.*`.
    pub extensions: Vec<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Limits {
    pub memory_mb: u32,
    pub deadline_ms: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            memory_mb: 32,
            deadline_ms: 200,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error("manifest is not valid TOML for this schema: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("plugin id `{0}` must be lower-case letters, digits, `.` and `-`")]
    BadId(String),
    #[error("`{0}` is not a .wasm file name; precompiled artifacts and paths are not accepted")]
    BadWasmName(String),
    #[error("memory_mb must be 1..={MAX_MEMORY_MB}, got {0}")]
    BadMemory(u32),
    #[error("deadline_ms must be 1..={MAX_DEADLINE_MS}, got {0}")]
    BadDeadline(u32),
}

impl Manifest {
    pub fn parse(text: &str) -> Result<Self, ManifestError> {
        let manifest: Self = toml::from_str(text)?;
        let id = &manifest.plugin.id;
        let id_ok = !id.is_empty()
            && id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-');
        if !id_ok {
            return Err(ManifestError::BadId(id.clone()));
        }
        let wasm = &manifest.plugin.wasm;
        let stem = wasm.strip_suffix(".wasm").unwrap_or_default();
        if stem.is_empty() || wasm.contains(['/', '\\']) || wasm.starts_with('.') {
            return Err(ManifestError::BadWasmName(wasm.clone()));
        }
        let Limits {
            memory_mb,
            deadline_ms,
        } = manifest.limits;
        if !(1..=MAX_MEMORY_MB).contains(&memory_mb) {
            return Err(ManifestError::BadMemory(memory_mb));
        }
        if !(1..=MAX_DEADLINE_MS).contains(&deadline_ms) {
            return Err(ManifestError::BadDeadline(deadline_ms));
        }
        Ok(manifest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAIKIN: &str = include_str!("../../../plugins/daikin-remote/plugin.toml");

    #[test]
    fn parses_the_daikin_manifest() {
        let manifest = Manifest::parse(DAIKIN).unwrap();
        assert_eq!(manifest.plugin.id, "dev.conol.daikin-remote");
        let mode = &manifest.capabilities["0x0201/0x001c"];
        assert_eq!(mode.choices.len(), 3);
        assert_eq!(mode.choices[0].value, penatia_core::model::Value::Int(3));
        assert_eq!(manifest.permissions.serial, ["/dev/ttyACM0"]);
        assert!(manifest.permissions.net.is_empty());
        assert!(!manifest.permissions.kv);
        assert!(manifest.provides.clusters.contains(&0x0201));
        assert_eq!(
            manifest.limits,
            Limits {
                memory_mb: 16,
                deadline_ms: 200
            }
        );
    }

    #[test]
    fn everything_is_denied_unless_listed() {
        let manifest =
            Manifest::parse("[plugin]\nid = \"a.b\"\nversion = \"1\"\nwasm = \"a.wasm\"\n")
                .unwrap();
        assert_eq!(manifest.permissions, Permissions::default());
        assert_eq!(manifest.limits, Limits::default());
    }

    fn with(plugin: &str, limits: &str) -> Result<Manifest, ManifestError> {
        Manifest::parse(&format!(
            "[plugin]\nversion = \"1\"\n{plugin}\n[limits]\n{limits}\n"
        ))
    }

    #[test]
    fn rejects_precompiled_artifacts_paths_and_excessive_limits() {
        let ok = "id = \"a.b\"\nwasm = \"a.wasm\"";
        assert!(with(ok, "").is_ok());
        for wasm in ["a.cwasm", "../a.wasm", "dir/a.wasm", ".wasm", "a"] {
            let plugin = format!("id = \"a.b\"\nwasm = \"{wasm}\"");
            assert!(
                matches!(with(&plugin, ""), Err(ManifestError::BadWasmName(_))),
                "{wasm}"
            );
        }
        assert!(matches!(
            with(ok, "memory_mb = 65"),
            Err(ManifestError::BadMemory(65))
        ));
        assert!(matches!(
            with(ok, "memory_mb = 0"),
            Err(ManifestError::BadMemory(0))
        ));
        assert!(matches!(
            with(ok, "deadline_ms = 1001"),
            Err(ManifestError::BadDeadline(1001))
        ));
        assert!(matches!(
            with("id = \"Bad Id\"\nwasm = \"a.wasm\"", ""),
            Err(ManifestError::BadId(_))
        ));
        assert!(matches!(
            with(ok, "threads = 4"),
            Err(ManifestError::Parse(_))
        ));
    }
}
