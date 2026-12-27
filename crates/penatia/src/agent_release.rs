//! Publisher CLI for signed `penatia-agent` releases (`penatia agent-release`).
//!
//! Private Ed25519 seeds live only on the offline publisher host and are never
//! printed, logged, or embedded into builds.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use ed25519_dalek::SigningKey;
use penatia_wire::release::{
    KeyId, MAX_ARTIFACT_SIZE, MAX_SIDECAR_BYTES, Manifest, ReleaseKeys, SignedRelease, Target,
    Version, check_executable_header, verify_artifact_reader, verify_manifest,
};
use rustix::fs::{self as rfs, AtFlags, FileType, Mode, OFlags};
use sha2::{Digest, Sha256};

#[derive(Subcommand)]
pub enum AgentReleaseCommand {
    /// Generate a new Ed25519 release signing seed with 0600 permissions.
    Keygen {
        /// Destination seed file (must not already exist; parent directory must be 0700).
        #[arg(long)]
        out: PathBuf,
    },
    /// Sign a release binary and write `<binary>.release` sidecar exclusively.
    Sign {
        /// Path to the 0600 Ed25519 private seed file.
        #[arg(long)]
        key: PathBuf,
        /// Canonical semantic version (MAJOR.MINOR.PATCH).
        #[arg(long)]
        version: Version,
        /// Target OS (`linux` or `macos`).
        #[arg(long)]
        os: String,
        /// Target CPU architecture (`x86_64` or `aarch64`).
        #[arg(long)]
        arch: String,
        /// Path to the agent executable to sign.
        binary: PathBuf,
    },
    /// Verify a release binary and its `.release` sidecar against public key(s).
    Verify {
        /// Trusted Ed25519 public key in 64-character lowercase hex (repeatable, max 4).
        #[arg(long = "key", required = true)]
        keys: Vec<String>,
        /// Path to the agent executable.
        binary: PathBuf,
        /// Path to the `.release` sidecar file.
        sidecar: PathBuf,
    },
}

pub fn run(command: AgentReleaseCommand) -> Result<()> {
    match command {
        AgentReleaseCommand::Keygen { out } => keygen(&out),
        AgentReleaseCommand::Sign {
            key,
            version,
            os,
            arch,
            binary,
        } => sign(&key, version, &os, &arch, &binary),
        AgentReleaseCommand::Verify {
            keys,
            binary,
            sidecar,
        } => verify(&keys, &binary, &sidecar),
    }
}

/// Resolve a path to `(parent_dir_fd, file_name)` without following symlinks
/// along the parent chain. Relative paths are resolved against current_dir first.
fn open_parent_nofollow(path: &Path) -> Result<(File, OsString)> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let file_name = abs
        .file_name()
        .context("path must name a file")?
        .to_os_string();
    let parent = abs.parent().context("path must have a parent directory")?;
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::DIRECTORY;
    let mut dir = rfs::open("/", flags, Mode::empty())
        .with_context(|| format!("opening root for {}", parent.display()))?;
    let mut normalized = Vec::new();
    for comp in parent.components() {
        match comp {
            Component::RootDir => normalized.clear(),
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Normal(name) => normalized.push(name),
            Component::Prefix(_) => bail!("unsupported path prefix"),
        }
    }
    for name in normalized {
        dir = rfs::openat(&dir, name, flags, Mode::empty()).with_context(|| {
            format!(
                "opening directory component {:?} in {} (symlinks refused)",
                name,
                parent.display()
            )
        })?;
    }
    Ok((dir.into(), file_name))
}

fn check_private_owner_and_mode(file: &File, exact_mode: u32, desc: &str) -> Result<()> {
    let meta = file.metadata()?;
    let euid = rustix::process::geteuid().as_raw();
    ensure!(
        meta.uid() == euid,
        "{desc} is not owned by the current user (uid {}, expected {euid})",
        meta.uid()
    );
    let actual = meta.mode() & 0o7777;
    ensure!(
        actual == exact_mode,
        "{desc} must have mode {:04o}, found {:04o}",
        exact_mode,
        actual
    );
    Ok(())
}

pub fn keygen(out: &Path) -> Result<()> {
    let (parent_fd, name) = open_parent_nofollow(out)?;
    check_private_owner_and_mode(&parent_fd, 0o700, "key directory")?;

    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|e| anyhow::anyhow!("OS entropy failed: {e}"))?;
    let signing = SigningKey::from_bytes(&seed);
    let verifying = signing.verifying_key();
    let pub_hex = hex::encode(verifying.as_bytes());
    let key_id = KeyId::from_verifying_key(&verifying);

    let mut content = hex::encode(seed);
    content.push('\n');

    let fd = rfs::openat(
        &parent_fd,
        &name,
        OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::RUSR | Mode::WUSR,
    )
    .with_context(|| format!("creating seed file {} exclusively", out.display()))?;
    let mut file = File::from(fd);
    let write_res = (|| -> io::Result<()> {
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        parent_fd.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = rfs::unlinkat(&parent_fd, &name, AtFlags::empty());
        return Err(err).with_context(|| format!("writing seed file {}", out.display()));
    }

    println!("public_key {pub_hex}");
    println!("key_id     {key_id}");
    Ok(())
}

fn load_seed(path: &Path) -> Result<SigningKey> {
    let (parent_fd, name) = open_parent_nofollow(path)?;
    check_private_owner_and_mode(&parent_fd, 0o700, "seed parent directory")?;
    let stat = rfs::statat(&parent_fd, &name, AtFlags::SYMLINK_NOFOLLOW)
        .with_context(|| format!("stating seed file {}", path.display()))?;
    ensure!(
        FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile,
        "seed file {} must be a regular file",
        path.display()
    );
    let file = File::from(
        rfs::openat(
            &parent_fd,
            &name,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
            Mode::empty(),
        )
        .with_context(|| format!("opening seed file {}", path.display()))?,
    );
    check_private_owner_and_mode(&file, 0o600, "seed file")?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= 128,
        "seed file has invalid size"
    );
    let mut raw = Vec::new();
    (&file).take(129).read_to_end(&mut raw)?;
    let text = std::str::from_utf8(&raw).context("seed file is not UTF-8")?;
    let hex_seed = text
        .strip_suffix('\n')
        .context("seed file must end with a single LF")?;
    ensure!(
        penatia_wire::is_hex(hex_seed, 64),
        "seed file must hold exactly 64 lowercase hex digits plus LF"
    );
    let mut seed = [0u8; 32];
    hex::decode_to_slice(hex_seed, &mut seed).context("decoding seed hex")?;
    Ok(SigningKey::from_bytes(&seed))
}

pub fn sign(key_path: &Path, version: Version, os: &str, arch: &str, binary: &Path) -> Result<()> {
    let target = Target::from_os_arch(os, arch)
        .with_context(|| format!("unsupported target {os}-{arch}"))?;
    let signing = load_seed(key_path)?;
    let key_id = KeyId::from_verifying_key(&signing.verifying_key());

    let mut file =
        File::open(binary).with_context(|| format!("opening binary {}", binary.display()))?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file(),
        "binary {} must be a regular file",
        binary.display()
    );

    let mut hasher = Sha256::new();
    let mut header = [0u8; 64];
    let mut header_len = 0usize;
    let mut total: u64 = 0;
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if header_len < header.len() {
            let take = (header.len() - header_len).min(n);
            header[header_len..header_len + take].copy_from_slice(&buf[..take]);
            header_len += take;
        }
        total = total.saturating_add(n as u64);
        ensure!(
            total <= u64::from(MAX_ARTIFACT_SIZE),
            "binary exceeds maximum size of {MAX_ARTIFACT_SIZE} bytes"
        );
        hasher.update(&buf[..n]);
    }
    ensure!(total >= 1, "binary must not be empty");
    check_executable_header(target, &header[..header_len])
        .with_context(|| format!("binary header does not match target {target}"))?;

    let sha256: [u8; 32] = hasher.finalize().into();
    let size = u32::try_from(total).context("binary size overflow")?;
    let manifest = Manifest::new(version, target, size, sha256)?;
    let signed = SignedRelease::sign(&signing, manifest);
    let sidecar_bytes = signed.encode_sidecar();

    let mut sidecar_name = binary
        .file_name()
        .context("binary path must name a file")?
        .to_os_string();
    sidecar_name.push(".release");
    let sidecar_path = binary.with_file_name(&sidecar_name);
    let (parent_fd, name) = open_parent_nofollow(&sidecar_path)?;
    let out_fd = rfs::openat(
        &parent_fd,
        &name,
        OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::ROTH,
    )
    .with_context(|| format!("creating sidecar {} exclusively", sidecar_path.display()))?;
    let mut out_file = File::from(out_fd);
    let write_res = (|| -> io::Result<()> {
        out_file.write_all(sidecar_bytes.as_bytes())?;
        out_file.sync_all()?;
        parent_fd.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = rfs::unlinkat(&parent_fd, &name, AtFlags::empty());
        return Err(err).with_context(|| format!("writing sidecar {}", sidecar_path.display()));
    }

    println!("target     {target}");
    println!("version    {version}");
    println!("size       {size}");
    println!("sha256     {}", hex::encode(sha256));
    println!("key_id     {key_id}");
    println!("sidecar    {}", sidecar_path.display());
    Ok(())
}

pub fn verify(keys_hex: &[String], binary: &Path, sidecar: &Path) -> Result<()> {
    let keys = ReleaseKeys::from_hex(keys_hex.iter().map(String::as_str))
        .context("invalid --key public key(s)")?;
    ensure!(!keys.is_empty(), "at least one --key is required");

    let mut sidecar_file =
        File::open(sidecar).with_context(|| format!("opening sidecar {}", sidecar.display()))?;
    let mut sidecar_bytes = Vec::new();
    (&mut sidecar_file)
        .take((MAX_SIDECAR_BYTES + 1) as u64)
        .read_to_end(&mut sidecar_bytes)?;
    let signed = SignedRelease::decode_sidecar(&sidecar_bytes)
        .with_context(|| format!("invalid release sidecar {}", sidecar.display()))?;
    let key_id =
        verify_manifest(&keys, &signed).context("manifest signature verification failed")?;

    let bin_file =
        File::open(binary).with_context(|| format!("opening binary {}", binary.display()))?;
    verify_artifact_reader(&signed.manifest, bin_file)
        .with_context(|| format!("binary verification failed for {}", binary.display()))?;

    println!("status     ok");
    println!("target     {}", signed.manifest.target);
    println!("version    {}", signed.manifest.version);
    println!("size       {}", signed.manifest.size);
    println!("sha256     {}", hex::encode(signed.manifest.sha256));
    println!("key_id     {key_id}");
    Ok(())
}
