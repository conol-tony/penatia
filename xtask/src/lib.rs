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

pub struct AgentFixtures {
    pub dir: PathBuf,
    pub public_key: String,
    pub key_id: String,
}

/// Build disposable native `penatia-agent` fixture binaries (`9.0.0`, `9.1.0`,
/// `9.2.0` crashing in probation, `9.3.0`, and `9.4.0`), signed with a fresh
/// throwaway Ed25519 key via the real `penatia agent-release` CLI.
pub fn build_agent_fixtures(out_dir: &Path) -> Result<AgentFixtures> {
    use std::os::unix::fs::PermissionsExt;

    const SENTINEL: &str = ".penatia-agent-fixtures";

    let root = workspace_root();
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let base_target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target"));
    let target_dir = base_target.join("agent-fixtures-build");
    let penatia_bin = base_target.join("debug/penatia");
    if !penatia_bin.is_file() {
        let st = Command::new(&cargo)
            .current_dir(&root)
            .args(["build", "--locked", "-p", "penatia"])
            .status()
            .context("building penatia CLI")?;
        ensure!(st.success(), "building penatia failed");
    }

    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;

    let specs = [
        ("9.0.0", false),
        ("9.1.0", false),
        ("9.2.0", true), // crashes after durable probation boot counting, before confirm
        ("9.3.0", false),
        ("9.4.0", false),
    ];

    // Never remove arbitrary existing directories or user-added files. Refuse
    // non-empty destinations without our sentinel marker, and clean ONLY the
    // exact generated paths recorded in our sentinel manifest (B12).
    match fs::symlink_metadata(out_dir) {
        Ok(meta) => {
            ensure!(
                meta.file_type().is_dir(),
                "fixture output path {} exists and is not a real directory",
                out_dir.display()
            );
            let sentinel_path = out_dir.join(SENTINEL);
            let is_empty = fs::read_dir(out_dir)?.next().is_none();
            if !is_empty && !sentinel_path.is_file() {
                bail!(
                    "refusing to overwrite non-empty directory {} without {} marker",
                    out_dir.display(),
                    SENTINEL
                );
            }
            if sentinel_path.is_file() {
                let raw = fs::read_to_string(&sentinel_path)?;
                let mut lines = raw.lines();
                if let Some(header) = lines.next()
                    && header == "penatia-agent-fixtures-v1"
                {
                    for rel in lines {
                        if rel.is_empty() || rel.starts_with('/') || rel.contains("..") {
                            continue;
                        }
                        let p = out_dir.join(rel);
                        if let Ok(m) = fs::symlink_metadata(&p)
                            && m.file_type().is_file()
                        {
                            let _ = fs::remove_file(&p);
                        }
                    }
                    // Remove `keys` dir ONLY if empty after removing our tracked seed.
                    let key_dir = out_dir.join("keys");
                    if key_dir.is_dir() && fs::read_dir(&key_dir)?.next().is_none() {
                        let _ = fs::remove_dir(&key_dir);
                    }
                } else {
                    // Legacy v0 sentinel: remove ONLY the exact known fixture paths.
                    let _ = fs::remove_file(out_dir.join("keys/fixture.seed"));
                    let _ = fs::remove_file(out_dir.join("manifest.json"));
                    for (ver, _) in specs {
                        let base = format!("penatia-agent-{ver}-{os}-{arch}");
                        let _ = fs::remove_file(out_dir.join(&base));
                        let _ = fs::remove_file(out_dir.join(format!("{base}.release")));
                    }
                }
                let _ = fs::remove_file(&sentinel_path);
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(out_dir)?;
        }
        Err(e) => return Err(e.into()),
    }
    fs::set_permissions(out_dir, fs::Permissions::from_mode(0o700))?;
    // Persist tracked paths incrementally BEFORE creating each file so an
    // interrupted first run (even right after keygen) cleans up cleanly on retry!
    let mut generated_files: Vec<String> = Vec::new();
    let write_sentinel = |files: &[String]| -> Result<()> {
        let mut body = String::from("penatia-agent-fixtures-v1\n");
        for f in files {
            body.push_str(f);
            body.push('\n');
        }
        fs::write(out_dir.join(SENTINEL), body)?;
        Ok(())
    };
    write_sentinel(&generated_files)?;
    let mut track = |rel: String| -> Result<()> {
        generated_files.push(rel);
        write_sentinel(&generated_files)
    };
    let key_dir = out_dir.join("keys");
    fs::create_dir_all(&key_dir)?;
    fs::set_permissions(&key_dir, fs::Permissions::from_mode(0o700))?;
    let seed_path = key_dir.join("fixture.seed");
    track("keys/fixture.seed".to_owned())?;

    let keygen = Command::new(&penatia_bin)
        .args(["agent-release", "keygen", "--out"])
        .arg(&seed_path)
        .output()
        .context("running penatia agent-release keygen")?;
    ensure!(
        keygen.status.success(),
        "keygen failed: {}",
        String::from_utf8_lossy(&keygen.stderr)
    );
    let stdout = String::from_utf8(keygen.stdout)?;
    let field = |name: &str| -> Result<String> {
        stdout
            .lines()
            .find_map(|l| l.strip_prefix(name).map(|rest| rest.trim().to_owned()))
            .with_context(|| format!("missing {name} in keygen output"))
    };
    let public_key = field("public_key")?;
    let key_id = field("key_id")?;

    for (ver, crash) in specs {
        let build_id = format!("f{:0>11}", ver.replace('.', ""));
        let status = Command::new(&cargo)
            .current_dir(&root)
            .args([
                "build",
                "--locked",
                "-p",
                "penatia-agent",
                "--features",
                "test-fixtures",
                "--target-dir",
            ])
            .arg(&target_dir)
            .env("CARGO_PROFILE_DEV_DEBUG", "0")
            .env("CARGO_PROFILE_DEV_STRIP", "debuginfo")
            .env("PENATIA_AGENT_BUILD", &build_id)
            .env("PENATIA_FIXTURE_VERSION", ver)
            .env("PENATIA_FIXTURE_TRUSTED_KEYS", &public_key)
            .env(
                "PENATIA_FIXTURE_CRASH_PROBATION",
                if crash { "1" } else { "0" },
            )
            .env("PENATIA_FIXTURE_POLL_SECS", "2")
            .env("PENATIA_FIXTURE_PROBATION_SECS", "15")
            .status()
            .with_context(|| format!("building agent fixture {ver}"))?;
        ensure!(status.success(), "building agent fixture {ver} failed");

        let built = target_dir.join("debug/penatia-agent");
        let asset_name = format!("penatia-agent-{ver}-{os}-{arch}");
        let dest = out_dir.join(&asset_name);
        track(asset_name.clone())?;
        fs::copy(&built, &dest)?;
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o755))?;

        // Independently verify embedded identity via `--version`.
        let ver_check = Command::new(&dest)
            .arg("--version")
            .output()
            .with_context(|| format!("running --version on fixture {ver}"))?;
        ensure!(ver_check.status.success(), "fixture {ver} --version failed");
        let expected_ver_line = format!("penatia-agent {ver} {os}-{arch} {build_id}\n");
        let actual_ver_line = String::from_utf8_lossy(&ver_check.stdout);
        ensure!(
            actual_ver_line == expected_ver_line,
            "fixture {ver} --version mismatch: got `{actual_ver_line}`, expected `{expected_ver_line}`"
        );

        let sidecar_name = format!("{asset_name}.release");
        let sidecar = out_dir.join(&sidecar_name);
        track(sidecar_name)?;
        let sign = Command::new(&penatia_bin)
            .args([
                "agent-release",
                "sign",
                "--key",
                seed_path.to_str().unwrap(),
                "--version",
                ver,
                "--os",
                os,
                "--arch",
                arch,
            ])
            .arg(&dest)
            .output()
            .with_context(|| format!("signing fixture {ver}"))?;
        ensure!(
            sign.status.success(),
            "signing fixture {ver} failed: {}",
            String::from_utf8_lossy(&sign.stderr)
        );
        let verify = Command::new(&penatia_bin)
            .args(["agent-release", "verify", "--key", &public_key])
            .arg(&dest)
            .arg(&sidecar)
            .output()
            .with_context(|| format!("verifying fixture {ver}"))?;
        ensure!(
            verify.status.success(),
            "verifying fixture {ver} failed: {}",
            String::from_utf8_lossy(&verify.stderr)
        );
    }

    track("manifest.json".to_owned())?;
    fs::write(
        out_dir.join("manifest.json"),
        format!(
            "{{\"public_key\":\"{public_key}\",\"key_id\":\"{key_id}\",\"os\":\"{os}\",\"arch\":\"{arch}\"}}\n"
        ),
    )?;

    Ok(AgentFixtures {
        dir: out_dir.to_path_buf(),
        public_key,
        key_id,
    })
}
