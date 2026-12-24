//! Build a plugin crate into a Wasm component.
//!
//! A plugin is compiled for `wasm32-unknown-unknown` — a core module with no
//! WASI imports, so the only imports it can have are the ones in
//! `wit/plugin.wit` — and then wrapped into a component with `wit-component`.
//! No external tool (`cargo-component`, `wasm-tools`) is needed.
//!
//! The output is a portable `.wasm` component. Nothing here precompiles it:
//! the host JIT-compiles it when it loads (DR-0011).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};

/// A plugin directory under `plugins/` and the crate it holds.
pub struct Plugin {
    pub dir: &'static str,
    pub package: &'static str,
}

pub const DAIKIN_REMOTE: Plugin = Plugin {
    dir: "daikin-remote",
    package: "penatia-plugin-daikin-remote",
};
pub const TEST_FIXTURE: Plugin = Plugin {
    dir: "test-fixture",
    package: "penatia-plugin-test-fixture",
};
pub const HOST: Plugin = Plugin {
    dir: "host",
    package: "penatia-plugin-host-monitor",
};
pub const PLUGINS: [&Plugin; 3] = [&DAIKIN_REMOTE, &HOST, &TEST_FIXTURE];

/// A built and packaged plugin: `target/plugins/<dir>/`.
pub struct Packaged {
    pub wasm: PathBuf,
    pub manifest: PathBuf,
    pub sha256: String,
}

pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives in the workspace")
        .into()
}

/// Compile, componentize and package one plugin.
pub fn build_plugin(plugin: &Plugin) -> Result<Packaged> {
    let root = workspace_root();
    // A target directory of its own: this runs from inside `cargo test`, which
    // may hold the lock on the main one.
    let guests = root.join("target/guests");
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let status = Command::new(cargo)
        .current_dir(&root)
        .args([
            "build",
            "--release",
            "--locked",
            "--target",
            "wasm32-unknown-unknown",
        ])
        .args(["--package", plugin.package])
        .arg("--target-dir")
        .arg(&guests)
        // Flags meant for the host build (coverage, sanitizers) do not apply.
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .status()
        .context("running cargo")?;
    ensure!(
        status.success(),
        "building {} for wasm32-unknown-unknown failed",
        plugin.package
    );

    let module_path = guests
        .join("wasm32-unknown-unknown/release")
        .join(format!("{}.wasm", plugin.package.replace('-', "_")));
    let module = fs::read(&module_path).with_context(|| format!("{}", module_path.display()))?;
    let component = wit_component::ComponentEncoder::default()
        .module(&module)
        .context("reading the component type embedded by wit-bindgen")?
        .validate(true)
        .encode()
        .context("encoding the component")?;

    let manifest_source = root.join("plugins").join(plugin.dir).join("plugin.toml");
    let mut manifest: toml::Table = fs::read_to_string(&manifest_source)
        .with_context(|| format!("{}", manifest_source.display()))?
        .parse()
        .context("parsing plugin.toml")?;
    let sha256 = hex::encode(Sha256::digest(&component));
    let Some(toml::Value::Table(section)) = manifest.get_mut("plugin") else {
        bail!("{} has no [plugin] table", manifest_source.display());
    };
    let wasm_name = section
        .get("wasm")
        .and_then(toml::Value::as_str)
        .context("[plugin] wasm is missing")?
        .to_owned();
    section.insert("sha256".into(), toml::Value::String(sha256.clone()));

    let out = root.join("target/plugins").join(plugin.dir);
    fs::create_dir_all(&out)?;
    let packaged = Packaged {
        wasm: out.join(wasm_name),
        manifest: out.join("plugin.toml"),
        sha256,
    };
    fs::write(&packaged.wasm, component)?;
    fs::write(&packaged.manifest, toml::to_string(&manifest)?)?;
    Ok(packaged)
}
