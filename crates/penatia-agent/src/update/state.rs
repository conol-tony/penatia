//! Durable update configuration, state journal (`update-state.json`),
//! failed-version suppression, symlink-safe directory/lock helpers, and the
//! shared production recovery/commit/confirm/restore state machine.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use penatia_wire::release::{ReasonCode, UpdateState, Version};
use rustix::fs::{self as rfs, AtFlags, FileType, Mode as RMode, OFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const CONFIG_FILE_NAME: &str = "update.json";
pub const STATE_FILE_NAME: &str = "update-state.json";
pub const LOCK_FILE_NAME: &str = "lock";
pub const PREV_FILE_NAME: &str = "penatia-agent.prev";
pub const MAX_CONFIG_BYTES: u64 = 512;
pub const MAX_STATE_BYTES: u64 = 16 * 1024;
pub const MAX_BAD_ENTRIES: usize = 16;
pub const MAX_INSTALL_ATTEMPTS: u8 = 3;
pub const MAX_PROBATION_STARTS: u8 = 3;
pub const COOLDOWN_SECS: i64 = 86_400; // 24 hours
#[cfg(not(feature = "test-fixtures"))]
pub const DEFAULT_PROBATION_SECS: i64 = 600; // 10 minutes

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalModeSetting {
    Auto,
    Notify,
    Off,
}

impl LocalModeSetting {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "auto" => Some(Self::Auto),
            "notify" => Some(Self::Notify),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModeSource {
    Default,
    ConfigFile,
    Env,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateConfigFile {
    pub v: u8,
    pub mode: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PendingPhase {
    Install,
    Restore,
}

/// Returns true iff `name` is an exact managed temp backup filename
/// (`penatia-agent.prev.tmp-<16 lowercase hex>`).
pub fn is_managed_backup_tmp(name: &str) -> bool {
    let Some(hex_part) = name.strip_prefix("penatia-agent.prev.tmp-") else {
        return false;
    };
    penatia_wire::is_hex(hex_part, 16)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupMeta {
    pub version: String,
    pub sha256: String,
    pub size: u32,
}

/// Recorded ownership proof for an in-flight temporary backup file
/// (`penatia-agent.prev.tmp-<16-hex>`) so boot/removal cleanup ONLY removes
/// files explicitly created by this updater and NEVER touches unrelated files
/// matching the filename pattern (R4-2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupTempRecord {
    pub name: String,
    pub version: String,
    pub sha256: String,
    pub size: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dev: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ino: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingMeta {
    pub phase: PendingPhase,
    pub from: String,
    pub to: String,
    pub sha256: String,
    /// For `PendingPhase::Restore`, records the exact SHA-256 of the abandoned
    /// `to` binary being replaced so interrupted restores still verify live bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abandoned_sha256: Option<String>,
    pub started_at: i64,
    pub deadline: i64,
    pub starts: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LastResult {
    pub version: Option<String>,
    pub state: String,
    pub code: Option<String>,
    pub at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BadVersion {
    pub version: String,
    pub attempts: u8,
    pub until: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateStateFile {
    pub v: u8,
    pub install_path: String,
    #[serde(default)]
    pub live_sha256: Option<String>,
    pub backup: Option<BackupMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_tmp: Option<BackupTempRecord>,
    pub pending: Option<PendingMeta>,
    pub last: Option<LastResult>,
    // Required field (no #[serde(default)]): a journal missing `bad` is corrupt
    // so retry counters can never be silently reset.
    pub bad: Vec<BadVersion>,
}

impl UpdateStateFile {
    pub fn empty(install_path: String, live_sha256: Option<String>) -> Self {
        Self {
            v: 1,
            install_path,
            live_sha256,
            backup: None,
            backup_tmp: None,
            pending: None,
            last: None,
            bad: Vec::new(),
        }
    }

    pub fn validate(&self) -> Result<(), ReasonCode> {
        if self.v != 1 || self.install_path.is_empty() || self.bad.len() > MAX_BAD_ENTRIES {
            return Err(ReasonCode::History);
        }
        if let Some(ref h) = self.live_sha256
            && !penatia_wire::is_hex(h, 64)
        {
            return Err(ReasonCode::History);
        }
        if let Some(ref b) = self.backup
            && (b.version.parse::<Version>().is_err()
                || !penatia_wire::is_hex(&b.sha256, 64)
                || b.size == 0)
        {
            return Err(ReasonCode::History);
        }
        if let Some(ref bt) = self.backup_tmp
            && (!is_managed_backup_tmp(&bt.name)
                || bt.version.parse::<Version>().is_err()
                || !penatia_wire::is_hex(&bt.sha256, 64)
                || bt.size == 0
                || bt.dev.is_some() != bt.ino.is_some()
                || self.bad.is_empty())
        {
            return Err(ReasonCode::History);
        }
        let mut seen = BTreeSet::new();
        for b in &self.bad {
            let v = b
                .version
                .parse::<Version>()
                .map_err(|_| ReasonCode::History)?;
            if b.attempts == 0 || b.attempts > MAX_INSTALL_ATTEMPTS || !seen.insert(v) {
                return Err(ReasonCode::History);
            }
        }
        if let Some(ref p) = self.pending {
            let from_v = p.from.parse::<Version>().map_err(|_| ReasonCode::History)?;
            let to_v = p.to.parse::<Version>().map_err(|_| ReasonCode::History)?;
            if !penatia_wire::is_hex(&p.sha256, 64)
                || from_v == to_v
                || p.deadline < p.started_at
                || p.starts > MAX_PROBATION_STARTS
            {
                return Err(ReasonCode::History);
            }
            if let Some(ref r) = p.reason
                && r.parse::<ReasonCode>().is_err()
            {
                return Err(ReasonCode::History);
            }
            match p.phase {
                PendingPhase::Install => {
                    if to_v <= from_v {
                        return Err(ReasonCode::History);
                    }
                    // Install intent requires matching backup metadata and a charged attempt.
                    let Some(ref b) = self.backup else {
                        return Err(ReasonCode::History);
                    };
                    if b.version != p.from || !seen.contains(&to_v) {
                        return Err(ReasonCode::History);
                    }
                }
                PendingPhase::Restore => {
                    if p.reason.is_none() {
                        return Err(ReasonCode::History);
                    }
                    let Some(ref b) = self.backup else {
                        return Err(ReasonCode::History);
                    };
                    if b.version != p.from || b.sha256 != p.sha256 || !seen.contains(&to_v) {
                        return Err(ReasonCode::History);
                    }
                    let Some(ref ab) = p.abandoned_sha256 else {
                        return Err(ReasonCode::History);
                    };
                    if !penatia_wire::is_hex(ab, 64) {
                        return Err(ReasonCode::History);
                    }
                }
            }
        } else if self.backup.is_some() && self.live_sha256.is_none() {
            // Retained rollback backup without pending state requires a recorded
            // live digest so `--rollback` can verify what it is replacing.
            return Err(ReasonCode::History);
        }
        if let Some(ref l) = self.last {
            if let Some(ref v) = l.version
                && v.parse::<Version>().is_err()
            {
                return Err(ReasonCode::History);
            }
            if l.state.parse::<UpdateState>().is_err() {
                return Err(ReasonCode::History);
            }
            if let Some(ref c) = l.code
                && c.parse::<ReasonCode>().is_err()
            {
                return Err(ReasonCode::History);
            }
        }
        Ok(())
    }

    pub fn is_suppressed(&self, version: Version, now_unix: i64) -> bool {
        let s = version.to_string();
        self.bad
            .iter()
            .any(|b| b.version == s && (b.attempts >= MAX_INSTALL_ATTEMPTS || now_unix < b.until))
    }

    /// Charge an install attempt with a provisional 24 h cooldown BEFORE
    /// running `--self-test` or swapping so a pre-swap crash cannot loop.
    pub fn charge_attempt(
        &mut self,
        version: Version,
        current: Version,
        now_unix: i64,
    ) -> Result<(), ReasonCode> {
        let s = version.to_string();
        if let Some(entry) = self.bad.iter_mut().find(|b| b.version == s) {
            if entry.attempts >= MAX_INSTALL_ATTEMPTS || now_unix < entry.until {
                return Err(ReasonCode::History);
            }
            entry.attempts = entry.attempts.saturating_add(1).min(MAX_INSTALL_ATTEMPTS);
            entry.until = now_unix.saturating_add(COOLDOWN_SECS);
            return Ok(());
        }
        if self.bad.len() >= MAX_BAD_ENTRIES {
            let floor = self
                .backup
                .as_ref()
                .and_then(|b| b.version.parse::<Version>().ok())
                .map_or(current, |bv| current.min(bv));
            self.bad.retain(|b| {
                let Ok(v) = b.version.parse::<Version>() else {
                    return true;
                };
                v > floor || now_unix < b.until
            });
            if self.bad.len() >= MAX_BAD_ENTRIES {
                return Err(ReasonCode::History);
            }
        }
        self.bad.push(BadVersion {
            version: s,
            attempts: 1,
            until: now_unix.saturating_add(COOLDOWN_SECS),
        });
        Ok(())
    }

    pub fn record_failure_cooldown(&mut self, version: Version, now_unix: i64) {
        let s = version.to_string();
        let until = now_unix.saturating_add(COOLDOWN_SECS);
        if let Some(entry) = self.bad.iter_mut().find(|b| b.version == s) {
            entry.until = entry.until.max(until);
        } else if self.bad.len() < MAX_BAD_ENTRIES {
            self.bad.push(BadVersion {
                version: s,
                attempts: 1,
                until,
            });
        }
    }

    /// Clear ONLY the waiting cooldown for `version` once confirmed `applied`,
    /// preserving its lifetime `attempts` count across any future rollback so
    /// confirm -> rollback -> retry can never exceed `MAX_INSTALL_ATTEMPTS`.
    pub fn clear_cooldown_on_confirm(&mut self, version: Version) {
        let s = version.to_string();
        if let Some(entry) = self.bad.iter_mut().find(|b| b.version == s) {
            entry.until = 0;
        }
    }
}

/// Check that an ancestor directory cannot be tampered with by another
/// non-root user: owned by root or `euid`, and not group/world-writable
/// unless the sticky bit (`01000`, e.g., `/tmp`) is set on a root-owned dir.
fn check_ancestor_dir(meta: &std::fs::Metadata, euid: u32) -> io::Result<()> {
    let uid = meta.uid();
    let mode = meta.mode();
    if uid != 0 && uid != euid {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let writable_other = (mode & 0o022) != 0;
    let sticky_root = uid == 0 && (mode & 0o1000) != 0;
    if writable_other && !sticky_root {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

/// Open an absolute directory path descriptor-relative without following
/// symlinks, checking every ancestor directory's ownership & permissions.
/// When `require_private_leaf` is true, the final directory MUST be owned by
/// `euid` with exact mode `0700` (no group/other/special bits).
pub fn open_dir_nofollow_checked(
    path: &Path,
    create: bool,
    require_private_leaf: bool,
) -> io::Result<File> {
    if !path.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let euid = rustix::process::geteuid().as_raw();
    let flags =
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::DIRECTORY;
    let mut dir = File::from(rfs::open("/", flags, RMode::empty())?);
    check_ancestor_dir(&dir.metadata()?, euid)?;

    let mut parts = Vec::new();
    for part in path.components() {
        match part {
            Component::RootDir => {}
            Component::Normal(name) => parts.push(name),
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        }
    }

    for (idx, name) in parts.iter().enumerate() {
        let is_leaf = idx + 1 == parts.len();
        let open = |d: &File| rfs::openat(d, *name, flags, RMode::empty());
        let next = match open(&dir) {
            Err(rustix::io::Errno::NOENT) if create => {
                rfs::mkdirat(&dir, *name, RMode::RWXU)?;
                open(&dir)?
            }
            other => other?,
        };
        dir = File::from(next);
        let meta = dir.metadata()?;
        if is_leaf && require_private_leaf {
            if meta.uid() != euid || (meta.mode() & 0o7777) != 0o700 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        } else {
            check_ancestor_dir(&meta, euid)?;
        }
    }
    Ok(dir)
}

/// Open the exclusive agent lock file inside `config_dir` without following
/// symlinks, enforcing regular-file, ownership, `0600`, and single hard link.
pub fn open_lock_nofollow(config_dir: &File) -> io::Result<File> {
    let fd = rfs::openat(
        config_dir,
        LOCK_FILE_NAME,
        OFlags::CREATE | OFlags::APPEND | OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        RMode::RUSR | RMode::WUSR,
    )?;
    let file = File::from(fd);
    let meta = file.metadata()?;
    let euid = rustix::process::geteuid().as_raw();
    if !meta.is_file() || meta.uid() != euid || meta.nlink() != 1 || (meta.mode() & 0o7777) != 0o600
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(file)
}

pub fn check_private_file(file: &File, exact_mode: u32) -> io::Result<()> {
    let meta = file.metadata()?;
    if meta.uid() != rustix::process::geteuid().as_raw()
        || (meta.mode() & 0o7777) != exact_mode
        || !meta.is_file()
        || meta.nlink() != 1
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

pub fn read_private_file(dir: &File, name: &str, max_bytes: u64) -> io::Result<Option<Vec<u8>>> {
    let stat = match rfs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(s) => s,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let file = File::from(rfs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::NOCTTY,
        RMode::empty(),
    )?);
    check_private_file(&file, 0o600)?;
    let meta = file.metadata()?;
    if meta.len() > max_bytes {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    (&file).take(max_bytes + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != meta.len() || bytes.len() as u64 > max_bytes {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Some(bytes))
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtomicWriteFault {
    CreateTmp,
    PartialWrite,
    SyncTmp,
    Rename,
    SyncParentAfterRename,
}

fn write_atomic_private_impl(
    dir: &File,
    name: &str,
    bytes: &[u8],
    #[cfg(test)] fault: Option<(AtomicWriteFault, bool, &mut usize)>,
) -> io::Result<()> {
    let tmp = format!(".{name}-{:016x}.tmp", rand::random::<u64>());
    #[cfg(test)]
    let (fault_kind, preserve_tmp, hits) = match fault {
        Some((k, p, h)) => (Some(k), p, Some(h)),
        None => (None, false, None),
    };
    #[cfg(test)]
    if fault_kind == Some(AtomicWriteFault::CreateTmp) {
        if let Some(h) = hits {
            *h += 1;
        }
        return Err(io::Error::other("injected CreateTmp fault"));
    }
    let mut file = File::from(rfs::openat(
        dir,
        &tmp,
        OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        RMode::RUSR | RMode::WUSR,
    )?);
    let res = (|| -> io::Result<()> {
        #[cfg(test)]
        if fault_kind == Some(AtomicWriteFault::PartialWrite) {
            let cut = (bytes.len() / 2).max(1).min(bytes.len());
            file.write_all(&bytes[..cut])?;
            if let Some(h) = hits {
                *h += 1;
            }
            return Err(io::Error::other("injected PartialWrite fault"));
        }
        file.write_all(bytes)?;
        #[cfg(test)]
        if fault_kind == Some(AtomicWriteFault::SyncTmp) {
            if let Some(h) = hits {
                *h += 1;
            }
            return Err(io::Error::other("injected SyncTmp fault"));
        }
        file.sync_all()?;
        #[cfg(test)]
        if fault_kind == Some(AtomicWriteFault::Rename) {
            if let Some(h) = hits {
                *h += 1;
            }
            return Err(io::Error::other("injected Rename fault"));
        }
        rfs::renameat(dir, &tmp, dir, name)?;
        #[cfg(test)]
        if fault_kind == Some(AtomicWriteFault::SyncParentAfterRename) {
            if let Some(h) = hits {
                *h += 1;
            }
            return Err(io::Error::other("injected SyncParentAfterRename fault"));
        }
        dir.sync_all()?;
        Ok(())
    })();
    #[cfg(test)]
    let should_unlink = res.is_err() && !preserve_tmp;
    #[cfg(not(test))]
    let should_unlink = res.is_err();
    if should_unlink {
        let _ = rfs::unlinkat(dir, &tmp, AtFlags::empty());
    }
    res
}

pub fn write_atomic_private(dir: &File, name: &str, bytes: &[u8]) -> io::Result<()> {
    write_atomic_private_impl(
        dir,
        name,
        bytes,
        #[cfg(test)]
        None,
    )
}

pub fn load_config(
    config_dir: &File,
    env_override: Option<&str>,
) -> Result<(LocalModeSetting, ModeSource), ReasonCode> {
    if let Some(raw) = env_override {
        let mode = LocalModeSetting::parse(raw).ok_or(ReasonCode::Config)?;
        return Ok((mode, ModeSource::Env));
    }
    match read_private_file(config_dir, CONFIG_FILE_NAME, MAX_CONFIG_BYTES) {
        Ok(None) => Ok((LocalModeSetting::Auto, ModeSource::Default)),
        Ok(Some(bytes)) => {
            let parsed: UpdateConfigFile =
                serde_json::from_slice(&bytes).map_err(|_| ReasonCode::Config)?;
            if parsed.v != 1 {
                return Err(ReasonCode::Config);
            }
            let mode = LocalModeSetting::parse(&parsed.mode).ok_or(ReasonCode::Config)?;
            Ok((mode, ModeSource::ConfigFile))
        }
        Err(_) => Err(ReasonCode::Config),
    }
}

pub enum StateLoad {
    Missing,
    Loaded(Box<UpdateStateFile>),
    Foreign(String),
    Corrupt,
}

pub fn load_state(config_dir: &File, expected_install_path: &str) -> StateLoad {
    let raw = match read_private_file(config_dir, STATE_FILE_NAME, MAX_STATE_BYTES) {
        Ok(None) => return StateLoad::Missing,
        Ok(Some(bytes)) => bytes,
        Err(_) => return StateLoad::Corrupt,
    };
    let Ok(parsed) = serde_json::from_slice::<UpdateStateFile>(&raw) else {
        return StateLoad::Corrupt;
    };
    if parsed.validate().is_err() {
        return StateLoad::Corrupt;
    }
    if parsed.install_path != expected_install_path {
        return StateLoad::Foreign(parsed.install_path);
    }
    StateLoad::Loaded(Box::new(parsed))
}

pub fn save_state(config_dir: &File, state: &UpdateStateFile) -> io::Result<()> {
    // Validate state invariants BEFORE serializing so an invalid journal can
    // never be persisted to disk (R3-3).
    state
        .validate()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid update state"))?;
    let bytes =
        serde_json::to_vec(state).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if bytes.len() as u64 > MAX_STATE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "state too large",
        ));
    }
    write_atomic_private(config_dir, STATE_FILE_NAME, &bytes)
}

#[cfg(test)]
pub fn save_state_with_fault(
    config_dir: &File,
    state: &UpdateStateFile,
    fault: AtomicWriteFault,
    preserve_tmp_on_fault: bool,
    hits: &mut usize,
) -> io::Result<()> {
    state
        .validate()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid update state"))?;
    let bytes =
        serde_json::to_vec(state).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if bytes.len() as u64 > MAX_STATE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "state too large",
        ));
    }
    write_atomic_private_impl(
        config_dir,
        STATE_FILE_NAME,
        &bytes,
        Some((fault, preserve_tmp_on_fault, hits)),
    )
}

#[cfg(test)]
pub fn sha256_file(path: &Path) -> io::Result<(String, u64)> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 16 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        hasher.update(&buf[..n]);
    }
    Ok((hex::encode(hasher.finalize()), total))
}

pub fn sha256_opened(file: &File) -> io::Result<(String, u64)> {
    use std::io::Seek;
    let mut dup = file.try_clone()?;
    dup.seek(io::SeekFrom::Start(0))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 16 * 1024];
    let mut total = 0u64;
    loop {
        let n = dup.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        hasher.update(&buf[..n]);
    }
    Ok((hex::encode(hasher.finalize()), total))
}

/// Evaluate whether `install_path` is an eligible automatic-update target.
pub fn check_install_path_policy(
    home: &Path,
    exe_path: &Path,
    explicit_auto: bool,
) -> Result<PathBuf, ReasonCode> {
    if !exe_path.is_absolute() {
        return Err(ReasonCode::Unsupported);
    }
    if exe_path.file_name().and_then(|s| s.to_str()) != Some("penatia-agent") {
        return Err(ReasonCode::Unsupported);
    }
    for comp in exe_path.components() {
        if let Component::Normal(part) = comp
            && part == "target"
        {
            return Err(ReasonCode::Unsupported);
        }
    }
    for prefix in [
        "/usr", "/bin", "/sbin", "/opt", "/var", "/nix", "/snap", "/Library", "/System",
    ] {
        if exe_path.starts_with(prefix) {
            return Err(ReasonCode::Unsupported);
        }
    }
    let standard = home.join(".local/bin/penatia-agent");
    if exe_path != standard && !explicit_auto {
        return Err(ReasonCode::Unsupported);
    }
    Ok(exe_path.to_path_buf())
}

// ============================================================================
// Shared Production Recovery, Commit, Confirm, and Restore Engine
// ============================================================================

/// Identity of an opened executable image on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageIdentity {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub sha256: String,
    pub nlink: u64,
}

/// Persistent operations boundary shared between the real filesystem runtime
/// (`RealOps`), the fault-injecting real-directory replay harness, and the
/// exhaustive crash-point BFS model checker (`SimOps`).
pub trait UpdateOps {
    fn now_unix(&self) -> i64;
    /// Inspect and hash the live executable on disk (boot/offline paths).
    fn read_live_image(&self) -> Result<ImageIdentity, ReasonCode>;
    /// O(1) identity check that the live executable still matches `expected`
    /// `(dev, ino, size, uid, mode)` without re-hashing on the report thread.
    fn check_live_matches(&self, expected: &ImageIdentity) -> Result<(), ReasonCode>;
    /// Inspect and hash `.prev` backup (returns `Ok(None)` if missing).
    fn read_prev_image(&self) -> Result<Option<ImageIdentity>, ReasonCode>;
    /// Inspect staged file attributes (O(1) identity check against the still-open
    /// verified descriptor).
    fn check_staged_matches(
        &self,
        staged_name: &str,
        expected_dev: u64,
        expected_ino: u64,
        expected_size: u32,
        expected_sha256: &str,
    ) -> Result<(), ReasonCode>;
    /// Check temp backup identity matches the opened verified backup handle
    /// `(dev, ino, size)` before promoting it to `.prev`.
    fn check_backup_tmp_matches(
        &self,
        tmp_name: &str,
        expected_dev: u64,
        expected_ino: u64,
        expected_meta: &BackupMeta,
    ) -> Result<(), ReasonCode>;
    /// Durably persist `update-state.json` (temp write + sync + rename + dir sync).
    fn save_journal(&mut self, state: &UpdateStateFile) -> Result<(), ReasonCode>;
    /// Atomically move temporary backup to `penatia-agent.prev`.
    fn rename_backup_tmp_to_prev(&mut self, tmp_name: &str) -> Result<(), ReasonCode>;
    /// Atomically move staged candidate to live executable.
    fn rename_staged_to_live(&mut self, staged_name: &str) -> Result<(), ReasonCode>;
    /// Ensure `.prev` is owner-executable (0700) and synced before restore rename.
    fn ensure_prev_executable(&mut self) -> Result<(), ReasonCode>;
    /// Atomically move `penatia-agent.prev` to live executable.
    fn rename_prev_to_live(&mut self) -> Result<(), ReasonCode>;
    /// Remove `penatia-agent.prev` (only called when redundant hard link to live).
    fn unlink_prev(&mut self) -> Result<(), ReasonCode>;
    /// Sync install directory metadata.
    fn sync_install_dir(&mut self) -> Result<(), ReasonCode>;
    /// Sync staging directory metadata.
    fn sync_staging_dir(&mut self) -> Result<(), ReasonCode>;
}

/// Outcome of running boot recovery on a loaded `UpdateStateFile`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BootOutcome {
    /// Normal startup (no pending install/restore).
    Ready {
        state: UpdateState,
        subject: Option<Version>,
        code: Option<ReasonCode>,
    },
    /// Candidate binary is live and within probation budget; start watchdog.
    Probation {
        version: Version,
        starts: u8,
        started_at: i64,
        deadline: i64,
        live_image: ImageIdentity,
    },
    /// Verified rollback succeeded on disk; caller MUST `exec` the restored live image.
    RestoredExec {
        abandoned: Version,
        reason: ReasonCode,
    },
    /// Boot count persistence failed for an active probation candidate; caller
    /// MUST restore/exit and NEVER enter normal operation as an uncounted candidate.
    UncountedProbationFailed {
        version: Version,
        live_sha256: String,
        code: ReasonCode,
    },
    /// Recovery failed or state/bytes were inconsistent; fail closed to manual mode.
    ManualRequired {
        subject: Option<Version>,
        code: ReasonCode,
    },
}

/// Outcome of running atomic swap commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommitOutcome {
    /// Swap completed and synced; caller MUST `exec` the new live image.
    SwappedExec,
    /// Failed cleanly BEFORE renaming staged -> live (old binary still live).
    PreRenameFailed(ReasonCode),
    /// Failed AFTER renaming staged -> live (e.g., `sync_install_dir` I/O error).
    /// Caller MUST freeze further installs and reconcile rather than pretending
    /// pre-swap failure.
    AmbiguousPostRename(ReasonCode),
}

/// Production boot recovery driven directly over [`UpdateOps`].
pub fn run_boot_recovery(
    ops: &mut impl UpdateOps,
    current_version: Version,
    state: &mut UpdateStateFile,
) -> BootOutcome {
    let now_unix = ops.now_unix();
    let live = match ops.read_live_image() {
        Ok(img) => img,
        Err(code) => {
            return BootOutcome::ManualRequired {
                subject: None,
                code,
            };
        }
    };

    let Some(pending) = state.pending.clone() else {
        // Normal boot: verify live bytes match saved live_sha256 if recorded!
        // If someone replaced the binary out-of-band without updating the journal,
        // refuse to continue with stale metadata.
        if let Some(ref recorded) = state.live_sha256
            && recorded != &live.sha256
        {
            return BootOutcome::ManualRequired {
                subject: None,
                code: ReasonCode::History,
            };
        }
        // R3-3: If a previous interrupted recovery unlinked `.prev` (or left a
        // redundant copy of the currently running version) before crashing prior
        // to clearing `state.backup`, retire the stale same-version proof now!
        if let Some(backup) = state.backup.clone()
            && backup.version == current_version.to_string()
            && backup.sha256 == live.sha256
        {
            let prev_matches_live = match ops.read_prev_image() {
                Ok(Some(prev)) => {
                    (prev.dev == live.dev && prev.ino == live.ino)
                        || (prev.sha256 == backup.sha256 && prev.size == u64::from(backup.size))
                }
                Ok(None) => false,
                Err(code) => {
                    return BootOutcome::ManualRequired {
                        subject: None,
                        code,
                    };
                }
            };
            if prev_matches_live {
                if let Err(code) = ops.unlink_prev() {
                    return BootOutcome::ManualRequired {
                        subject: None,
                        code,
                    };
                }
                if let Err(code) = ops.sync_install_dir() {
                    return BootOutcome::ManualRequired {
                        subject: None,
                        code,
                    };
                }
            }
            state.backup = None;
            state.live_sha256 = Some(live.sha256);
            if let Err(code) = ops.save_journal(state) {
                return BootOutcome::ManualRequired {
                    subject: None,
                    code,
                };
            }
        }
        if let Some(ref last) = state.last
            && let Ok(last_st) = last.state.parse::<UpdateState>()
            && matches!(
                last_st,
                UpdateState::Applied | UpdateState::Failed | UpdateState::RolledBack
            )
        {
            return BootOutcome::Ready {
                state: last_st,
                subject: last.version.as_deref().and_then(|s| s.parse().ok()),
                code: last.code.as_deref().and_then(|s| s.parse().ok()),
            };
        }
        return BootOutcome::Ready {
            state: UpdateState::Idle,
            subject: None,
            code: None,
        };
    };

    match pending.phase {
        PendingPhase::Install => {
            let from_ver = pending.from.parse::<Version>().ok();
            let to_ver = pending.to.parse::<Version>().ok();
            let expected_old_sha = state.backup.as_ref().map(|b| b.sha256.as_str());

            // Branch 1: Swap was interrupted BEFORE staged -> live completed.
            // Must match BOTH version AND exact old binary digest!
            if from_ver == Some(current_version) && expected_old_sha == Some(live.sha256.as_str()) {
                // R3-3: Retire redundant `.prev` AND stale backup metadata in the
                // SAME first-boot recovery transition for BOTH hard-link AND copy
                // backups (and even when `.prev` was already unlinked before a
                // second crash!). Never unlink an unrelated `.prev` file (R3-2).
                let expected_backup_size = state.backup.as_ref().map(|b| u64::from(b.size));
                let redundant_prev = match ops.read_prev_image() {
                    Ok(Some(prev)) => {
                        (prev.dev == live.dev && prev.ino == live.ino)
                            || (prev.sha256 == live.sha256
                                && expected_backup_size == Some(prev.size))
                    }
                    Ok(None) => false,
                    Err(code) => {
                        return BootOutcome::ManualRequired {
                            subject: to_ver,
                            code,
                        };
                    }
                };
                if redundant_prev {
                    if let Err(code) = ops.unlink_prev() {
                        return BootOutcome::ManualRequired {
                            subject: to_ver,
                            code,
                        };
                    }
                    if let Err(code) = ops.sync_install_dir() {
                        return BootOutcome::ManualRequired {
                            subject: to_ver,
                            code,
                        };
                    }
                }
                state.backup = None;
                state.pending = None;
                state.live_sha256 = Some(live.sha256);
                if let Some(tv) = to_ver {
                    state.record_failure_cooldown(tv, now_unix);
                }
                state.last = Some(LastResult {
                    version: Some(pending.to),
                    state: UpdateState::Failed.as_str().to_owned(),
                    code: Some(ReasonCode::Swap.as_str().to_owned()),
                    at: now_unix,
                });
                if let Err(code) = ops.save_journal(state) {
                    return BootOutcome::ManualRequired {
                        subject: to_ver,
                        code,
                    };
                }
                return BootOutcome::Ready {
                    state: UpdateState::Failed,
                    subject: to_ver,
                    code: Some(ReasonCode::Swap),
                };
            }

            // Branch 2: Candidate binary IS live (must match version AND pending sha256).
            if let Some(tv) = to_ver
                && tv == current_version
                && live.sha256 == pending.sha256
            {
                // Expire immediately if deadline elapsed, start cap reached, OR
                // wall clock jumped backward before `started_at`!
                let clock_expired = now_unix >= pending.deadline || now_unix < pending.started_at;
                if clock_expired || pending.starts >= MAX_PROBATION_STARTS {
                    return match run_restore_backup(
                        ops,
                        state,
                        &pending.sha256,
                        tv,
                        ReasonCode::Probation,
                    ) {
                        Ok(()) => BootOutcome::RestoredExec {
                            abandoned: tv,
                            reason: ReasonCode::Probation,
                        },
                        Err(code) => BootOutcome::ManualRequired {
                            subject: Some(tv),
                            code,
                        },
                    };
                }

                // Increment & durably persist boot count BEFORE any network/report work!
                // If journal persistence fails, NEVER enter normal operation as an
                // uncounted probation candidate!
                let next_starts = pending.starts.saturating_add(1);
                if let Some(ref mut p) = state.pending {
                    p.starts = next_starts;
                }
                state.last = Some(LastResult {
                    version: Some(pending.to),
                    state: UpdateState::Probation.as_str().to_owned(),
                    code: None,
                    at: now_unix,
                });
                if let Err(code) = ops.save_journal(state) {
                    return BootOutcome::UncountedProbationFailed {
                        version: tv,
                        live_sha256: live.sha256,
                        code,
                    };
                }
                return BootOutcome::Probation {
                    version: tv,
                    starts: next_starts,
                    started_at: pending.started_at,
                    deadline: pending.deadline,
                    live_image: live,
                };
            }

            // Live bytes do not match either expected old or expected new image.
            BootOutcome::ManualRequired {
                subject: to_ver,
                code: ReasonCode::History,
            }
        }
        PendingPhase::Restore => {
            let from_ver = pending.from.parse::<Version>().ok();
            let to_ver = pending.to.parse::<Version>().ok();
            let reason = pending
                .reason
                .as_deref()
                .and_then(|s| s.parse::<ReasonCode>().ok())
                .unwrap_or(ReasonCode::Probation);

            // Already running old image: must verify EXACT restored bytes match `pending.sha256`!
            // Uses shared `run_finalize_completed_restore` (never unlinks `.prev`, R3-2).
            if from_ver == Some(current_version) && live.sha256 == pending.sha256 {
                let Some(tv) = to_ver else {
                    return BootOutcome::ManualRequired {
                        subject: None,
                        code: ReasonCode::History,
                    };
                };
                if let Err(code) =
                    run_finalize_completed_restore(ops, state, live.sha256, tv, reason)
                {
                    return BootOutcome::ManualRequired {
                        subject: Some(tv),
                        code,
                    };
                }
                return BootOutcome::Ready {
                    state: UpdateState::RolledBack,
                    subject: Some(tv),
                    code: Some(reason),
                };
            }

            // Still running abandoned new image: MUST verify live bytes match exact
            // `pending.abandoned_sha256` before finishing restore!
            if let Some(tv) = to_ver
                && tv == current_version
                && let Some(ref abandoned_sha) = pending.abandoned_sha256
                && live.sha256 == *abandoned_sha
            {
                return match run_restore_backup(ops, state, abandoned_sha, tv, reason) {
                    Ok(()) => BootOutcome::RestoredExec {
                        abandoned: tv,
                        reason,
                    },
                    Err(code) => BootOutcome::ManualRequired {
                        subject: Some(tv),
                        code,
                    },
                };
            }

            BootOutcome::ManualRequired {
                subject: to_ver,
                code: ReasonCode::History,
            }
        }
    }
}

/// Production atomic swap sequence driven directly over [`UpdateOps`].
#[allow(clippy::too_many_arguments)]
pub fn run_commit_swap(
    ops: &mut impl UpdateOps,
    state: &mut UpdateStateFile,
    expected_live: &ImageIdentity,
    staged_name: &str,
    staged_dev: u64,
    staged_ino: u64,
    staged_size: u32,
    staged_sha256: &str,
    backup_tmp_name: &str,
    backup_tmp_dev: u64,
    backup_tmp_ino: u64,
    backup_meta: &BackupMeta,
    current_version: Version,
    target_version: Version,
    probation_secs: i64,
) -> CommitOutcome {
    let now_unix = ops.now_unix();
    if target_version <= current_version {
        return CommitOutcome::PreRenameFailed(ReasonCode::Downgrade);
    }
    // O(1) identity check that live binary still matches startup image (no 32 MiB re-hash on report loop!).
    if let Err(code) = ops.check_live_matches(expected_live) {
        return CommitOutcome::PreRenameFailed(code);
    }
    // Verify staged file identity still matches worker-verified open descriptor.
    if let Err(code) = ops.check_staged_matches(
        staged_name,
        staged_dev,
        staged_ino,
        staged_size,
        staged_sha256,
    ) {
        return CommitOutcome::PreRenameFailed(code);
    }
    // Verify temporary backup matches opened verified backup handle before promoting it.
    if let Err(code) =
        ops.check_backup_tmp_matches(backup_tmp_name, backup_tmp_dev, backup_tmp_ino, backup_meta)
    {
        return CommitOutcome::PreRenameFailed(code);
    }

    // 1. Durably invalidate prior backup metadata before replacing `.prev`.
    state.backup = None;
    if let Err(code) = ops.save_journal(state) {
        return CommitOutcome::PreRenameFailed(code);
    }

    // 2. Atomically move temp backup -> `.prev` and sync install dir.
    if let Err(code) = ops.rename_backup_tmp_to_prev(backup_tmp_name) {
        return CommitOutcome::PreRenameFailed(code);
    }
    if let Err(code) = ops.sync_install_dir() {
        return CommitOutcome::PreRenameFailed(code);
    }

    // 3. Persist backup proof and install intent (`starts=0`, deadline) BEFORE live rename!
    //    `backup_tmp` has already been promoted to `.prev`, so clear its temp record here.
    let to_str = target_version.to_string();
    state.backup_tmp = None;
    state.backup = Some(backup_meta.clone());
    state.pending = Some(PendingMeta {
        phase: PendingPhase::Install,
        from: current_version.to_string(),
        to: to_str.clone(),
        sha256: staged_sha256.to_owned(),
        abandoned_sha256: None,
        started_at: now_unix,
        deadline: now_unix.saturating_add(probation_secs),
        starts: 0,
        reason: None,
    });
    state.last = Some(LastResult {
        version: Some(to_str),
        state: UpdateState::Staged.as_str().to_owned(),
        code: None,
        at: now_unix,
    });
    if let Err(code) = ops.save_journal(state) {
        state.backup = None;
        state.pending = None;
        let _ = ops.unlink_prev();
        let _ = ops.sync_install_dir();
        return CommitOutcome::PreRenameFailed(code);
    }

    // 4. Atomically rename staged -> live. Once this succeeds, any subsequent
    //    sync failure is an ambiguous post-rename outcome (NOT pre-rename!).
    if let Err(code) = ops.rename_staged_to_live(staged_name) {
        // Rename failed before replacing live: clear install intent in memory
        // and on disk so a later commit never sees stale pending state.
        state.pending = None;
        state.backup = None;
        let _ = ops.unlink_prev();
        let _ = ops.sync_install_dir();
        if ops.save_journal(state).is_err() {
            return CommitOutcome::AmbiguousPostRename(code);
        }
        return CommitOutcome::PreRenameFailed(code);
    }
    if let Err(code) = ops.sync_staging_dir() {
        return CommitOutcome::AmbiguousPostRename(code);
    }
    if let Err(code) = ops.sync_install_dir() {
        return CommitOutcome::AmbiguousPostRename(code);
    }
    CommitOutcome::SwappedExec
}

/// Production probation confirmation driven directly over [`UpdateOps`].
/// Uses O(1) live identity validation (live SHA-256 was already verified at boot),
/// preserves lifetime attempt count while clearing cooldown, and persists
/// confirmation BEFORE clearing probation state.
pub fn run_confirm_probation(
    ops: &mut impl UpdateOps,
    state: &mut UpdateStateFile,
    expected_live: &ImageIdentity,
    current_version: Version,
) -> Result<(), ReasonCode> {
    let Some(ref pending) = state.pending else {
        return Err(ReasonCode::History);
    };
    if pending.phase != PendingPhase::Install
        || pending.to.parse::<Version>().ok() != Some(current_version)
        || expected_live.sha256 != pending.sha256
    {
        return Err(ReasonCode::History);
    }
    ops.check_live_matches(expected_live)?;
    let mut next = state.clone();
    next.pending = None;
    next.live_sha256 = Some(expected_live.sha256.clone());
    next.clear_cooldown_on_confirm(current_version);
    next.last = Some(LastResult {
        version: Some(current_version.to_string()),
        state: UpdateState::Applied.as_str().to_owned(),
        code: None,
        at: ops.now_unix(),
    });
    ops.save_journal(&next)?;
    *state = next;
    Ok(())
}

/// Shared finalizer for an already-completed restore (called by both boot
/// recovery and offline `--rollback`, R3-2). Never unlinks `.prev` because the
/// completed restore rename already consumed `.prev`; any file now occupying
/// `.prev` is unrelated and must be preserved. Propagates all durability errors.
pub fn run_finalize_completed_restore(
    ops: &mut impl UpdateOps,
    state: &mut UpdateStateFile,
    restored_sha256: String,
    abandoned_version: Version,
    reason: ReasonCode,
) -> Result<(), ReasonCode> {
    let now_unix = ops.now_unix();
    let mut next = state.clone();
    next.pending = None;
    next.backup = None;
    next.live_sha256 = Some(restored_sha256);
    next.record_failure_cooldown(abandoned_version, now_unix);
    next.last = Some(LastResult {
        version: Some(abandoned_version.to_string()),
        state: UpdateState::RolledBack.as_str().to_owned(),
        code: Some(reason.as_str().to_owned()),
        at: now_unix,
    });
    ops.save_journal(&next)?;
    *state = next;
    Ok(())
}

/// Production verified backup restoration driven directly over [`UpdateOps`].
/// ALWAYS refuses same-version restores BEFORE mutating history (R3-3), verifies
/// BOTH the live executable being replaced (`expected_live_sha`) AND the backup
/// image (`.prev` exact sha256 + size), journals `Restore` intent with both
/// digests before renaming, atomically renames `.prev` -> live, syncs install
/// dir, and finalizes `rolled-back`.
pub fn run_restore_backup(
    ops: &mut impl UpdateOps,
    state: &mut UpdateStateFile,
    expected_live_sha: &str,
    abandoned_version: Version,
    reason: ReasonCode,
) -> Result<(), ReasonCode> {
    let backup = state.backup.clone().ok_or(ReasonCode::History)?;
    let backup_ver = backup
        .version
        .parse::<Version>()
        .map_err(|_| ReasonCode::History)?;
    // R3-3: Refuse same-version or identical-digest restore BEFORE touching history!
    if backup_ver == abandoned_version || backup.sha256 == expected_live_sha {
        return Err(ReasonCode::History);
    }
    let live = ops.read_live_image()?;
    if live.sha256 != expected_live_sha {
        return Err(ReasonCode::History);
    }
    let prev = ops.read_prev_image()?.ok_or(ReasonCode::History)?;
    if prev.sha256 != backup.sha256 || prev.size != u64::from(backup.size) {
        return Err(ReasonCode::History);
    }
    ops.ensure_prev_executable()?;

    let now_unix = ops.now_unix();
    // Journal Restore intent + failure cooldown BEFORE replacing live.
    state.record_failure_cooldown(abandoned_version, now_unix);
    state.pending = Some(PendingMeta {
        phase: PendingPhase::Restore,
        from: backup.version.clone(),
        to: abandoned_version.to_string(),
        sha256: backup.sha256.clone(),
        abandoned_sha256: Some(expected_live_sha.to_owned()),
        started_at: now_unix,
        deadline: now_unix,
        starts: 0,
        reason: Some(reason.as_str().to_owned()),
    });
    ops.save_journal(state)?;

    // Atomic rename `.prev` -> live + directory sync.
    ops.rename_prev_to_live()?;
    ops.sync_install_dir()?;

    // Finalize journal after swap completes via shared finalizer.
    run_finalize_completed_restore(ops, state, backup.sha256, abandoned_version, reason)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    fn hash_tag(tag: &str) -> String {
        hex::encode(Sha256::digest(tag.as_bytes()))
    }

    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    enum SimFile {
        Old,
        New,
        Higher,
        Corrupt,
    }

    impl SimFile {
        fn sha(&self) -> String {
            match self {
                Self::Old => hash_tag("old-0.2.0"),
                Self::New => hash_tag("new-0.2.1"),
                Self::Higher => hash_tag("higher-0.2.2"),
                Self::Corrupt => hash_tag("corrupt-bytes"),
            }
        }
        fn size(&self) -> u32 {
            match self {
                Self::Old => 1000,
                Self::New => 1200,
                Self::Higher => 1300,
                Self::Corrupt => 1000,
            }
        }
        fn version(&self) -> Version {
            match self {
                Self::Old => Version(0, 2, 0),
                Self::New => Version(0, 2, 1),
                Self::Higher => Version(0, 2, 2),
                Self::Corrupt => Version(0, 2, 1),
            }
        }
        fn ino(&self) -> u64 {
            match self {
                Self::Old => 10,
                Self::New => 20,
                Self::Higher => 30,
                Self::Corrupt => 99,
            }
        }
        /// Distinct inode assigned to a copied backup so simulated copies NEVER
        /// share an inode with the live executable (R4-3).
        fn copy_ino(&self) -> u64 {
            self.ino() + 1000
        }
    }

    /// Simulated filesystem executing the EXACT production `run_boot_recovery`,
    /// `run_commit_swap`, `run_confirm_probation`, and `run_restore_backup`,
    /// capturing every intermediate crash snapshot (including pre-sync durable
    /// loss, journal temp write/sync/rename boundaries, and distinct copy inodes).
    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    struct SimDisk {
        live: Option<SimFile>,
        prev: Option<SimFile>,
        prev_is_copy: bool,
        backup_tmp: Option<SimFile>,
        backup_tmp_is_copy: bool,
        staged: Option<SimFile>,
        journal: String, // serialized UpdateStateFile JSON
        gateway_cred: String,
        conol_cfg: String,
    }

    struct RecordingSimOps {
        disk: SimDisk,
        now: i64,
        snapshots: Vec<SimDisk>,
        fail_save: bool,
        fail_sync_install: bool,
        fail_sync_after_live_rename: bool,
        live_renamed: bool,
    }

    impl RecordingSimOps {
        fn new(disk: SimDisk, now: i64) -> Self {
            Self {
                snapshots: vec![disk.clone()],
                disk,
                now,
                fail_save: false,
                fail_sync_install: false,
                fail_sync_after_live_rename: false,
                live_renamed: false,
            }
        }
        fn record(&mut self) {
            self.snapshots.push(self.disk.clone());
        }
        fn image_of_ino(f: &SimFile, ino: u64, nlink: u64) -> ImageIdentity {
            ImageIdentity {
                dev: 1,
                ino,
                size: u64::from(f.size()),
                sha256: f.sha(),
                nlink,
            }
        }
        fn live_nlink(&self, live: &SimFile) -> u64 {
            let mut n = 1u64;
            if !self.disk.prev_is_copy && self.disk.prev.as_ref() == Some(live) {
                n += 1;
            }
            if !self.disk.backup_tmp_is_copy && self.disk.backup_tmp.as_ref() == Some(live) {
                n += 1;
            }
            n
        }
    }

    impl UpdateOps for RecordingSimOps {
        fn now_unix(&self) -> i64 {
            self.now
        }
        fn read_live_image(&self) -> Result<ImageIdentity, ReasonCode> {
            let f = self.disk.live.as_ref().ok_or(ReasonCode::Io)?;
            Ok(Self::image_of_ino(f, f.ino(), self.live_nlink(f)))
        }
        fn check_live_matches(&self, expected: &ImageIdentity) -> Result<(), ReasonCode> {
            let cur = self.read_live_image()?;
            if cur.dev != expected.dev || cur.ino != expected.ino || cur.size != expected.size {
                return Err(ReasonCode::Swap);
            }
            Ok(())
        }
        fn read_prev_image(&self) -> Result<Option<ImageIdentity>, ReasonCode> {
            Ok(self.disk.prev.as_ref().map(|f| {
                let (ino, nlink) = if self.disk.prev_is_copy {
                    (f.copy_ino(), 1)
                } else {
                    let n = if self.disk.live.as_ref() == Some(f) {
                        self.live_nlink(f)
                    } else {
                        1
                    };
                    (f.ino(), n)
                };
                Self::image_of_ino(f, ino, nlink)
            }))
        }
        fn check_staged_matches(
            &self,
            _staged_name: &str,
            _expected_dev: u64,
            expected_ino: u64,
            expected_size: u32,
            expected_sha256: &str,
        ) -> Result<(), ReasonCode> {
            let f = self.disk.staged.as_ref().ok_or(ReasonCode::Io)?;
            if f.ino() != expected_ino || f.size() != expected_size || f.sha() != expected_sha256 {
                return Err(ReasonCode::Digest);
            }
            Ok(())
        }
        fn check_backup_tmp_matches(
            &self,
            _tmp_name: &str,
            _expected_dev: u64,
            expected_ino: u64,
            expected_meta: &BackupMeta,
        ) -> Result<(), ReasonCode> {
            let f = self.disk.backup_tmp.as_ref().ok_or(ReasonCode::Io)?;
            let actual_ino = if self.disk.backup_tmp_is_copy {
                f.copy_ino()
            } else {
                f.ino()
            };
            if actual_ino != expected_ino || f.size() != expected_meta.size {
                return Err(ReasonCode::History);
            }
            Ok(())
        }
        fn save_journal(&mut self, state: &UpdateStateFile) -> Result<(), ReasonCode> {
            // Mirror production `save_state` invariant validation BEFORE writing (R3-3).
            state.validate().map_err(|_| ReasonCode::History)?;
            if self.fail_save {
                return Err(ReasonCode::Io);
            }
            // Boundary 1: temp journal written+synced, rename not yet issued (old journal live).
            self.record();
            let encoded = serde_json::to_string(state).unwrap();
            let prev_journal = std::mem::replace(&mut self.disk.journal, encoded);
            // Boundary 2: atomic rename visible on disk, parent dir sync still pending!
            self.record();
            // Boundary 3 (if power lost before parent dir sync): rename lost -> old journal.
            if self.disk.journal != prev_journal {
                let mut reverted = self.disk.clone();
                reverted.journal = prev_journal;
                self.snapshots.push(reverted);
            }
            // Boundary 4: parent dir synced (new journal durable).
            self.record();
            Ok(())
        }
        fn rename_backup_tmp_to_prev(&mut self, _tmp_name: &str) -> Result<(), ReasonCode> {
            let before = self.disk.clone();
            let f = self.disk.backup_tmp.take().ok_or(ReasonCode::Swap)?;
            let is_copy = self.disk.backup_tmp_is_copy;
            self.disk.backup_tmp_is_copy = false;
            self.disk.prev = Some(f);
            self.disk.prev_is_copy = is_copy;
            // Pre-sync crash can observe EITHER post-rename OR pre-rename state!
            self.snapshots.push(before);
            self.record();
            Ok(())
        }
        fn rename_staged_to_live(&mut self, _staged_name: &str) -> Result<(), ReasonCode> {
            let before = self.disk.clone();
            let f = self.disk.staged.take().ok_or(ReasonCode::Swap)?;
            self.disk.live = Some(f);
            self.live_renamed = true;
            // Pre-sync crash can observe EITHER post-rename OR pre-rename state!
            self.snapshots.push(before);
            self.record();
            Ok(())
        }
        fn ensure_prev_executable(&mut self) -> Result<(), ReasonCode> {
            Ok(())
        }
        fn rename_prev_to_live(&mut self) -> Result<(), ReasonCode> {
            let before = self.disk.clone();
            let f = self.disk.prev.take().ok_or(ReasonCode::Swap)?;
            self.disk.prev_is_copy = false;
            self.disk.live = Some(f);
            self.snapshots.push(before);
            self.record();
            Ok(())
        }
        fn unlink_prev(&mut self) -> Result<(), ReasonCode> {
            let before = self.disk.clone();
            self.disk.prev = None;
            self.disk.prev_is_copy = false;
            self.snapshots.push(before);
            self.record();
            Ok(())
        }
        fn sync_install_dir(&mut self) -> Result<(), ReasonCode> {
            if self.fail_sync_install || (self.fail_sync_after_live_rename && self.live_renamed) {
                return Err(ReasonCode::Io);
            }
            self.record();
            Ok(())
        }
        fn sync_staging_dir(&mut self) -> Result<(), ReasonCode> {
            self.record();
            Ok(())
        }
    }

    fn parse_journal(j: &str) -> UpdateStateFile {
        serde_json::from_str(j).unwrap()
    }

    #[test]
    fn production_state_machine_exhaustive_crash_point_bfs() {
        // R3-4: Start BEFORE charging/staging/backup preparation, explore BOTH
        // hard-link AND copy backup modes, pre-sync rename outcomes (persisted
        // vs lost before dir sync), cooldown retry exhaustion (attempts 1..=3
        // -> 4th refused), successor upgrades (Old -> New -> Higher), second
        // crashes during recovery/restore/cleanup, deduplicated transition
        // edges, and shortest-trace predecessor tracking!
        let install_path = "/home/u/.local/bin/penatia-agent".to_owned();
        let clean_journal = UpdateStateFile::empty(install_path.clone(), Some(SimFile::Old.sha()));
        let init_disk = SimDisk {
            live: Some(SimFile::Old),
            prev: None,
            prev_is_copy: false,
            backup_tmp: None,
            backup_tmp_is_copy: false,
            staged: None,
            journal: serde_json::to_string(&clean_journal).unwrap(),
            gateway_cred: "cred-unchanged".into(),
            conol_cfg: "conol-unchanged".into(),
        };

        let key_of = |d: &SimDisk| format!("{d:?}");
        let init_key = key_of(&init_disk);
        let mut visited: BTreeSet<String> = BTreeSet::new();
        let mut predecessors: std::collections::HashMap<String, (String, String)> =
            std::collections::HashMap::new();
        let mut unique_edges: BTreeSet<(String, String, String)> = BTreeSet::new();
        let mut queue: VecDeque<SimDisk> = VecDeque::new();
        visited.insert(init_key.clone());
        queue.push_back(init_disk.clone());

        let format_trace = |preds: &std::collections::HashMap<String, (String, String)>,
                            end_key: &str|
         -> String {
            let mut steps = Vec::new();
            let mut cur = end_key.to_owned();
            while let Some((parent, action)) = preds.get(&cur) {
                steps.push(action.clone());
                cur = parent.clone();
            }
            steps.reverse();
            steps.join(" -> ")
        };

        let mut saw_applied_new = false;
        let mut saw_applied_higher = false;
        let mut saw_rolled_back = false;
        let mut saw_link_interrupted_recovery = false;
        let mut saw_copy_interrupted_recovery = false;
        let mut saw_exhausted_attempts = false;

        while let Some(disk) = queue.pop_front() {
            let from_key = key_of(&disk);
            assert_eq!(
                disk.gateway_cred,
                "cred-unchanged",
                "gateway cred modified along trace: {}",
                format_trace(&predecessors, &from_key)
            );
            assert_eq!(
                disk.conol_cfg,
                "conol-unchanged",
                "conol cfg modified along trace: {}",
                format_trace(&predecessors, &from_key)
            );
            assert!(
                matches!(
                    disk.live,
                    Some(SimFile::Old | SimFile::New | SimFile::Higher)
                ),
                "invalid live image along trace: {}",
                format_trace(&predecessors, &from_key)
            );
            let st_check = parse_journal(&disk.journal);
            assert!(
                st_check.validate().is_ok(),
                "invalid journal produced along trace: {}",
                format_trace(&predecessors, &from_key)
            );
            for b in &st_check.bad {
                assert!(
                    b.attempts <= MAX_INSTALL_ATTEMPTS,
                    "attempt bound exceeded along trace: {}",
                    format_trace(&predecessors, &from_key)
                );
            }

            let mut enqueue = |action: &str, snaps: Vec<SimDisk>| {
                for s in snaps {
                    let to_key = key_of(&s);
                    if to_key != from_key {
                        unique_edges.insert((from_key.clone(), action.to_owned(), to_key.clone()));
                    }
                    if visited.insert(to_key.clone()) {
                        predecessors.insert(to_key, (from_key.clone(), action.to_owned()));
                        queue.push_back(s);
                    }
                }
            };

            // Action 0a: Stage verified candidate (BEFORE charging or preparing backup — §8.1).
            if st_check.pending.is_none()
                && disk.staged.is_none()
                && disk.backup_tmp.is_none()
                && st_check.backup_tmp.is_none()
            {
                let target_img = match disk.live {
                    Some(SimFile::Old) => Some(SimFile::New),
                    Some(SimFile::New) => Some(SimFile::Higher),
                    _ => None,
                };
                if let Some(to_img) = target_img {
                    let mut d_stage = disk.clone();
                    d_stage.staged = Some(to_img);
                    enqueue("stage_verified", vec![d_stage]);
                }
            }

            // Action 0b: Charge install attempt + record `backup_tmp` durably
            // (separate persistence edge before creating temp backup file — §8.1).
            if st_check.pending.is_none()
                && let (Some(from_img), Some(to_img)) = (&disk.live, &disk.staged)
                && to_img.version() > from_img.version()
                && disk.backup_tmp.is_none()
                && st_check.backup_tmp.is_none()
            {
                let to_ver = to_img.version();
                let existing_attempts = st_check
                    .bad
                    .iter()
                    .find(|b| b.version == to_ver.to_string())
                    .map_or(0, |b| b.attempts);
                let base_t = if *from_img == SimFile::Old {
                    1000
                } else {
                    2000
                };
                let attempt_now = base_t + i64::from(existing_attempts) * (COOLDOWN_SECS + 10);
                let mut st_try = parse_journal(&disk.journal);
                match st_try.charge_attempt(to_ver, from_img.version(), attempt_now) {
                    Ok(()) => {
                        st_try.backup_tmp = Some(BackupTempRecord {
                            name: "penatia-agent.prev.tmp-0123456789abcdef".into(),
                            version: from_img.version().to_string(),
                            sha256: from_img.sha(),
                            size: from_img.size(),
                            dev: None,
                            ino: None,
                        });
                        let mut ops = RecordingSimOps::new(disk.clone(), attempt_now);
                        ops.save_journal(&st_try).unwrap();
                        enqueue("charge_and_record_backup_tmp", ops.snapshots);
                    }
                    Err(_) if existing_attempts >= MAX_INSTALL_ATTEMPTS => {
                        saw_exhausted_attempts = true;
                    }
                    Err(_) => {}
                }
            }

            // Action 0c: Create temporary backup file as EITHER hard link
            // (`backup_tmp_is_copy = false`, same inode as live) OR distinct-inode
            // copy (`backup_tmp_is_copy = true`, `ino = live.ino + 1000` — R4-3)!
            if st_check.pending.is_none()
                && let (Some(from_img), Some(to_img)) = (&disk.live, &disk.staged)
                && to_img.version() > from_img.version()
                && disk.backup_tmp.is_none()
                && st_check.backup_tmp.is_some()
            {
                for is_copy in [false, true] {
                    let mut d_prep = disk.clone();
                    d_prep.backup_tmp = Some(from_img.clone());
                    d_prep.backup_tmp_is_copy = is_copy;
                    let mut st_dev = parse_journal(&disk.journal);
                    if let Some(ref mut bt) = st_dev.backup_tmp {
                        bt.dev = Some(1);
                        bt.ino = Some(if is_copy {
                            from_img.copy_ino()
                        } else {
                            from_img.ino()
                        });
                    }
                    let mut ops = RecordingSimOps::new(d_prep.clone(), 1000);
                    ops.save_journal(&st_dev).unwrap();
                    enqueue(
                        if is_copy {
                            "prepare_backup_copy"
                        } else {
                            "prepare_backup_link"
                        },
                        ops.snapshots,
                    );
                }
            }

            // Action 1: Commit swap using the prepared hard-link OR distinct-inode copy backup!
            if st_check.pending.is_none()
                && let (Some(live_img), Some(staged_img), Some(btmp_img)) =
                    (&disk.live, &disk.staged, &disk.backup_tmp)
                && *btmp_img == *live_img
                && staged_img.version() > live_img.version()
                && st_check.backup_tmp.is_some()
            {
                let attempts_now = st_check
                    .bad
                    .iter()
                    .find(|b| b.version == staged_img.version().to_string())
                    .map_or(1, |b| b.attempts);
                let base_t = if *live_img == SimFile::Old {
                    1000
                } else {
                    2000
                };
                let commit_now =
                    base_t + i64::from(attempts_now.saturating_sub(1)) * (COOLDOWN_SECS + 10);
                let mut ops = RecordingSimOps::new(disk.clone(), commit_now);
                let mut st = parse_journal(&disk.journal);
                let live_id = ops.read_live_image().unwrap();
                let btmp_ino = if disk.backup_tmp_is_copy {
                    live_img.copy_ino()
                } else {
                    live_img.ino()
                };
                let bmeta = BackupMeta {
                    version: live_img.version().to_string(),
                    sha256: live_img.sha(),
                    size: live_img.size(),
                };
                let outcome = run_commit_swap(
                    &mut ops,
                    &mut st,
                    &live_id,
                    "stage.part",
                    1,
                    staged_img.ino(),
                    staged_img.size(),
                    &staged_img.sha(),
                    "penatia-agent.prev.tmp-0123456789abcdef",
                    1,
                    btmp_ino,
                    &bmeta,
                    live_img.version(),
                    staged_img.version(),
                    600,
                );
                assert_eq!(
                    outcome,
                    CommitOutcome::SwappedExec,
                    "commit failed along trace: {}",
                    format_trace(&predecessors, &from_key)
                );
                let live_swap_idx = ops
                    .snapshots
                    .iter()
                    .position(|s| s.live.as_ref() == Some(staged_img))
                    .expect("live must become staged");
                let intent_idx = ops
                    .snapshots
                    .iter()
                    .position(|s| parse_journal(&s.journal).pending.is_some())
                    .expect("install intent must be journaled");
                assert!(
                    intent_idx < live_swap_idx,
                    "install intent MUST be persisted BEFORE staged->live rename!"
                );
                enqueue(
                    if disk.backup_tmp_is_copy {
                        "commit_copy"
                    } else {
                        "commit_link"
                    },
                    ops.snapshots,
                );
            }

            // Action 2: REAL `run_boot_recovery` under bounded clock regimes!
            let (win_in, win_after, win_back) = match st_check.pending.as_ref() {
                Some(p) if p.phase == PendingPhase::Install => {
                    (p.started_at + 100, p.deadline + 100, p.started_at - 100)
                }
                Some(p) => (p.started_at, p.started_at, p.started_at),
                None => (1100, 1100, 1100),
            };
            let boot_clocks: &[i64] = if st_check
                .pending
                .as_ref()
                .is_some_and(|p| p.phase == PendingPhase::Install)
            {
                &[win_in, win_after, win_back]
            } else {
                &[win_in]
            };
            for &boot_now in boot_clocks {
                let mut ops = RecordingSimOps::new(disk.clone(), boot_now);
                let mut st = parse_journal(&disk.journal);
                let cur_ver = disk.live.as_ref().unwrap().version();
                let out = run_boot_recovery(&mut ops, cur_ver, &mut st);
                match out {
                    BootOutcome::Probation { starts, .. } => {
                        assert!(starts <= MAX_PROBATION_STARTS);
                        assert_eq!(boot_now, win_in);
                    }
                    BootOutcome::RestoredExec { .. } => {
                        saw_rolled_back = true;
                    }
                    BootOutcome::Ready {
                        state: UpdateState::Failed,
                        code: Some(ReasonCode::Swap),
                        ..
                    } => {
                        // R3-3 + R4-3: First recovery of interrupted swap MUST clear backup proof
                        // for BOTH hard-link (`prev.ino == live.ino`) AND distinct-inode copy
                        // (`prev.ino != live.ino`) backups!
                        assert!(
                            st.backup.is_none(),
                            "stale backup metadata survived first-boot recovery along trace: {}",
                            format_trace(&predecessors, &from_key)
                        );
                        if disk.prev.is_some() {
                            if disk.prev_is_copy {
                                saw_copy_interrupted_recovery = true;
                            } else {
                                saw_link_interrupted_recovery = true;
                            }
                        }
                    }
                    BootOutcome::Ready {
                        state: UpdateState::RolledBack,
                        ..
                    } => {
                        saw_rolled_back = true;
                    }
                    BootOutcome::Ready { .. } => {}
                    BootOutcome::ManualRequired { code, .. }
                    | BootOutcome::UncountedProbationFailed { code, .. } => {
                        panic!(
                            "unexpected failure ({code}) from clean crash state along trace: {}",
                            format_trace(&predecessors, &from_key)
                        );
                    }
                }
                enqueue("boot_recovery", ops.snapshots);
            }

            // Action 3: If pending Install and live == to, test REAL
            // `run_confirm_probation` and `run_restore_backup`.
            if let Some(PendingMeta {
                phase: PendingPhase::Install,
                ref to,
                ..
            }) = st_check.pending
                && let Ok(to_ver) = to.parse::<Version>()
                && disk.live.as_ref().map(SimFile::version) == Some(to_ver)
            {
                let mut ops_c = RecordingSimOps::new(disk.clone(), win_in);
                let mut st_c = parse_journal(&disk.journal);
                let live_id = ops_c.read_live_image().unwrap();
                run_confirm_probation(&mut ops_c, &mut st_c, &live_id, to_ver).unwrap();
                assert!(st_c.pending.is_none());
                assert_eq!(st_c.live_sha256.as_deref(), Some(live_id.sha256.as_str()));
                if to_ver == Version(0, 2, 1) {
                    saw_applied_new = true;
                } else if to_ver == Version(0, 2, 2) {
                    saw_applied_higher = true;
                }
                enqueue("confirm_probation", ops_c.snapshots);

                let mut ops_r = RecordingSimOps::new(disk.clone(), win_in);
                let mut st_r = parse_journal(&disk.journal);
                run_restore_backup(
                    &mut ops_r,
                    &mut st_r,
                    &live_id.sha256,
                    to_ver,
                    ReasonCode::Exec,
                )
                .unwrap();
                saw_rolled_back = true;
                enqueue("restore_backup", ops_r.snapshots);
            }
        }

        eprintln!(
            "production_state_machine_exhaustive_crash_point_bfs: visited {} unique disk states across {} unique edges",
            visited.len(),
            unique_edges.len()
        );
        assert!(visited.len() > 150, "explored {} states", visited.len());
        assert!(
            unique_edges.len() > 400,
            "explored {} edges",
            unique_edges.len()
        );
        assert!(saw_applied_new);
        assert!(saw_applied_higher);
        assert!(saw_rolled_back);
        assert!(
            saw_link_interrupted_recovery,
            "BFS must exercise same-inode hard-link interrupted-swap recovery"
        );
        assert!(
            saw_copy_interrupted_recovery,
            "BFS must exercise distinct-inode copy interrupted-swap recovery"
        );
        assert!(
            saw_exhausted_attempts,
            "BFS must explore retry+cooldown exhaustion up to MAX_INSTALL_ATTEMPTS"
        );
    }

    #[test]
    fn production_recovery_enforces_three_starts_corrupt_backup_io_failures_and_byte_binding() {
        let install_path = "/home/u/.local/bin/penatia-agent".to_owned();
        let mut st = UpdateStateFile::empty(install_path.clone(), Some(SimFile::Old.sha()));
        st.charge_attempt(Version(0, 2, 1), Version(0, 2, 0), 1000)
            .unwrap();
        st.backup = Some(BackupMeta {
            version: "0.2.0".into(),
            sha256: SimFile::Old.sha(),
            size: SimFile::Old.size(),
        });
        st.pending = Some(PendingMeta {
            phase: PendingPhase::Install,
            from: "0.2.0".into(),
            to: "0.2.1".into(),
            sha256: SimFile::New.sha(),
            abandoned_sha256: None,
            started_at: 1000,
            deadline: 1600,
            starts: 0,
            reason: None,
        });

        // 1. Failed boot-count save returns UncountedProbationFailed (NEVER ManualRequired!).
        let mut disk = SimDisk {
            live: Some(SimFile::New),
            prev: Some(SimFile::Old),
            prev_is_copy: true,
            backup_tmp: None,
            backup_tmp_is_copy: false,
            staged: None,
            journal: serde_json::to_string(&st).unwrap(),
            gateway_cred: "c".into(),
            conol_cfg: "c".into(),
        };
        {
            let mut ops_uncounted = RecordingSimOps::new(disk.clone(), 1100);
            ops_uncounted.fail_save = true;
            let mut s_u = parse_journal(&disk.journal);
            assert!(matches!(
                run_boot_recovery(&mut ops_uncounted, Version(0, 2, 1), &mut s_u),
                BootOutcome::UncountedProbationFailed {
                    code: ReasonCode::Io,
                    ..
                }
            ));
        }

        // 2. Exactly 3 probation starts allowed; 4th boot MUST restore!
        for expected_start in 1..=MAX_PROBATION_STARTS {
            let mut ops = RecordingSimOps::new(disk.clone(), 1100);
            let mut s = parse_journal(&disk.journal);
            let out = run_boot_recovery(&mut ops, Version(0, 2, 1), &mut s);
            assert!(matches!(
                out,
                BootOutcome::Probation {
                    version: Version(0, 2, 1),
                    starts,
                    started_at: 1000,
                    deadline: 1600,
                    ..
                } if starts == expected_start
            ));
            disk = ops.disk;
        }
        let mut ops4 = RecordingSimOps::new(disk.clone(), 1100);
        let mut s4 = parse_journal(&disk.journal);
        let out4 = run_boot_recovery(&mut ops4, Version(0, 2, 1), &mut s4);
        assert_eq!(
            out4,
            BootOutcome::RestoredExec {
                abandoned: Version(0, 2, 1),
                reason: ReasonCode::Probation,
            }
        );
        assert_eq!(ops4.disk.live, Some(SimFile::Old));

        // 3. Interrupted PendingPhase::Restore with DIFFERENT same-version live binary MUST fail closed!
        let mut restore_st = st.clone();
        restore_st.pending = Some(PendingMeta {
            phase: PendingPhase::Restore,
            from: "0.2.0".into(),
            to: "0.2.1".into(),
            sha256: SimFile::Old.sha(),
            abandoned_sha256: Some(SimFile::New.sha()),
            started_at: 1100,
            deadline: 1100,
            starts: 0,
            reason: Some("probation".into()),
        });
        assert!(restore_st.validate().is_ok());
        let bad_restore_disk = SimDisk {
            live: Some(SimFile::Corrupt), // same version 0.2.1, DIFFERENT bytes!
            prev: Some(SimFile::Old),
            prev_is_copy: true,
            backup_tmp: None,
            backup_tmp_is_copy: false,
            staged: None,
            journal: serde_json::to_string(&restore_st).unwrap(),
            gateway_cred: "c".into(),
            conol_cfg: "c".into(),
        };
        let mut ops_br = RecordingSimOps::new(bad_restore_disk, 1100);
        let mut s_br = restore_st.clone();
        assert_eq!(
            run_boot_recovery(&mut ops_br, Version(0, 2, 1), &mut s_br),
            BootOutcome::ManualRequired {
                subject: Some(Version(0, 2, 1)),
                code: ReasonCode::History,
            }
        );
        assert_eq!(ops_br.disk.live, Some(SimFile::Corrupt));

        // 4. Corrupt `.prev` backup MUST refuse restore and enter ManualRequired!
        let mut bad_prev_disk = disk.clone();
        bad_prev_disk.prev = Some(SimFile::Corrupt);
        let mut ops_bad = RecordingSimOps::new(bad_prev_disk, 1100);
        let mut s_bad = parse_journal(&disk.journal);
        assert_eq!(
            run_boot_recovery(&mut ops_bad, Version(0, 2, 1), &mut s_bad),
            BootOutcome::ManualRequired {
                subject: Some(Version(0, 2, 1)),
                code: ReasonCode::History,
            }
        );
        assert_eq!(ops_bad.disk.live, Some(SimFile::New));

        // 5. Failed journal save during probation confirm MUST NOT clear pending!
        let mut ops_io = RecordingSimOps::new(disk.clone(), 1100);
        ops_io.fail_save = true;
        let mut s_io = parse_journal(&disk.journal);
        let live_id = ops_io.read_live_image().unwrap();
        assert_eq!(
            run_confirm_probation(&mut ops_io, &mut s_io, &live_id, Version(0, 2, 1)),
            Err(ReasonCode::Io)
        );
        assert!(s_io.pending.is_some());

        // 6. Failed sync_install_dir AFTER live rename returns AmbiguousPostRename!
        let mut st_commit = UpdateStateFile::empty(install_path, Some(SimFile::Old.sha()));
        st_commit
            .charge_attempt(Version(0, 2, 1), Version(0, 2, 0), 1000)
            .unwrap();
        let disk_commit = SimDisk {
            live: Some(SimFile::Old),
            prev: None,
            prev_is_copy: false,
            backup_tmp: Some(SimFile::Old),
            backup_tmp_is_copy: false,
            staged: Some(SimFile::New),
            journal: serde_json::to_string(&st_commit).unwrap(),
            gateway_cred: "c".into(),
            conol_cfg: "c".into(),
        };
        let mut ops_amb = RecordingSimOps::new(disk_commit, 1000);
        ops_amb.fail_sync_after_live_rename = true;
        let live_id = ops_amb.read_live_image().unwrap();
        let bmeta = BackupMeta {
            version: "0.2.0".into(),
            sha256: SimFile::Old.sha(),
            size: SimFile::Old.size(),
        };
        assert_eq!(
            run_commit_swap(
                &mut ops_amb,
                &mut st_commit,
                &live_id,
                "stage-new.part",
                1,
                SimFile::New.ino(),
                SimFile::New.size(),
                &SimFile::New.sha(),
                "prev.tmp",
                1,
                SimFile::Old.ino(),
                &bmeta,
                Version(0, 2, 0),
                Version(0, 2, 1),
                600,
            ),
            CommitOutcome::AmbiguousPostRename(ReasonCode::Io)
        );
    }

    #[test]
    fn state_and_history_bounds_and_corruption_handling() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let cfg = open_dir_nofollow_checked(&root, false, true).unwrap();

        // Missing `bad` field is rejected as corrupt.
        write_atomic_private(
            &cfg,
            STATE_FILE_NAME,
            br#"{"v":1,"install_path":"/a/b","backup":null,"pending":null,"last":null}"#,
        )
        .unwrap();
        assert!(matches!(load_state(&cfg, "/a/b"), StateLoad::Corrupt));

        // Backup without `live_sha256` (when pending is None) is rejected as corrupt (R2-2).
        let mut no_live_hash = UpdateStateFile::empty("/a/b".into(), None);
        no_live_hash.backup = Some(BackupMeta {
            version: "0.2.0".into(),
            sha256: "a".repeat(64),
            size: 128,
        });
        assert!(no_live_hash.validate().is_err());

        // Corrupt JSON stays untouched on disk across repeated loads.
        write_atomic_private(&cfg, STATE_FILE_NAME, b"{not json").unwrap();
        assert!(matches!(load_state(&cfg, "/a/b"), StateLoad::Corrupt));
        assert!(matches!(load_state(&cfg, "/a/b"), StateLoad::Corrupt));
        assert_eq!(
            std::fs::read(root.join(STATE_FILE_NAME)).unwrap(),
            b"{not json"
        );

        // Foreign install path rejected.
        let mut st = UpdateStateFile::empty("/other/penatia-agent".into(), None);
        save_state(&cfg, &st).unwrap();
        assert!(matches!(load_state(&cfg, "/a/b"), StateLoad::Foreign(_)));

        // Install intent without backup metadata or without charged attempt is rejected.
        st.install_path = "/a/b".into();
        st.pending = Some(PendingMeta {
            phase: PendingPhase::Install,
            from: "0.2.0".into(),
            to: "0.2.1".into(),
            sha256: "a".repeat(64),
            abandoned_sha256: None,
            started_at: 1000,
            deadline: 1600,
            starts: 0,
            reason: None,
        });
        assert!(st.validate().is_err());
        st.pending = None;

        // 3 attempts + confirmation + rollback preserves lifetime attempt count (R2-3)!
        let v = Version(0, 2, 1);
        st.charge_attempt(v, Version(0, 2, 0), 1000).unwrap();
        assert!(st.is_suppressed(v, 1000 + COOLDOWN_SECS - 1));
        assert!(!st.is_suppressed(v, 1000 + COOLDOWN_SECS));
        st.charge_attempt(v, Version(0, 2, 0), 1000 + COOLDOWN_SECS)
            .unwrap();
        st.charge_attempt(v, Version(0, 2, 0), 1000 + 2 * COOLDOWN_SECS)
            .unwrap();
        // Confirming on 3rd attempt clears cooldown (`until = 0`) but preserves `attempts = 3`!
        st.clear_cooldown_on_confirm(v);
        assert_eq!(
            st.bad
                .iter()
                .find(|b| b.version == "0.2.1")
                .unwrap()
                .attempts,
            3
        );
        // Operator rolls back -> record_failure_cooldown keeps attempts=3 -> 4th attempt ALWAYS refused!
        st.record_failure_cooldown(v, 1000 + 3 * COOLDOWN_SECS);
        assert!(st.is_suppressed(v, 1000 + 100 * COOLDOWN_SECS));
        assert!(
            st.charge_attempt(v, Version(0, 2, 0), 1000 + 100 * COOLDOWN_SECS)
                .is_err()
        );
    }

    #[test]
    fn confirm_probation_rejects_replaced_live_image() {
        let mut st = UpdateStateFile::empty("/bin/penatia-agent".into(), Some(SimFile::Old.sha()));
        st.charge_attempt(Version(0, 2, 1), Version(0, 2, 0), 1000)
            .unwrap();
        st.backup = Some(BackupMeta {
            version: SimFile::Old.version().to_string(),
            sha256: SimFile::Old.sha(),
            size: SimFile::Old.size(),
        });
        st.pending = Some(PendingMeta {
            phase: PendingPhase::Install,
            from: "0.2.0".into(),
            to: "0.2.1".into(),
            sha256: SimFile::New.sha(),
            abandoned_sha256: None,
            started_at: 1000,
            deadline: 1600,
            starts: 1,
            reason: None,
        });
        let expected_boot = ImageIdentity {
            sha256: SimFile::New.sha(),
            size: u64::from(SimFile::New.size()),
            dev: 1,
            ino: SimFile::New.ino(),
            nlink: 1,
        };
        // Live binary was silently replaced by an unexpected image -> confirmation MUST fail!
        let disk = SimDisk {
            live: Some(SimFile::Corrupt),
            prev: Some(SimFile::Old),
            prev_is_copy: true,
            backup_tmp: None,
            backup_tmp_is_copy: false,
            staged: None,
            journal: serde_json::to_string(&st).unwrap(),
            gateway_cred: "gw".into(),
            conol_cfg: "conol".into(),
        };
        let mut ops = RecordingSimOps::new(disk, 1050);
        assert_eq!(
            run_confirm_probation(&mut ops, &mut st, &expected_boot, Version(0, 2, 1)),
            Err(ReasonCode::Swap)
        );
        assert!(
            st.pending.is_some(),
            "pending must remain armed on mismatch"
        );
    }

    #[test]
    fn same_version_restore_and_invalid_journal_write_are_refused() {
        // R3-3: run_restore_backup MUST refuse same-version restore BEFORE
        // touching history or writing a journal, and save_state MUST refuse
        // invalid state structs without writing!
        let mut st = UpdateStateFile::empty("/bin/penatia-agent".into(), Some(SimFile::Old.sha()));
        st.backup = Some(BackupMeta {
            version: "0.2.0".into(),
            sha256: SimFile::Old.sha(),
            size: SimFile::Old.size(),
        });
        let disk = SimDisk {
            live: Some(SimFile::Old),
            prev: Some(SimFile::Old),
            prev_is_copy: true,
            backup_tmp: None,
            backup_tmp_is_copy: false,
            staged: None,
            journal: serde_json::to_string(&st).unwrap(),
            gateway_cred: "gw".into(),
            conol_cfg: "conol".into(),
        };
        let mut ops = RecordingSimOps::new(disk, 1050);
        assert_eq!(
            run_restore_backup(
                &mut ops,
                &mut st,
                &SimFile::Old.sha(),
                Version(0, 2, 0),
                ReasonCode::Config
            ),
            Err(ReasonCode::History)
        );
        assert!(
            st.bad.is_empty(),
            "same-version restore refusal must NOT mutate bad history"
        );
        assert!(st.pending.is_none());

        // save_state refuses invalid journal (backup without live_sha256).
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let cfg = open_dir_nofollow_checked(&root, false, true).unwrap();
        let mut invalid = UpdateStateFile::empty("/a/b".into(), None);
        invalid.backup = Some(BackupMeta {
            version: "0.2.0".into(),
            sha256: "a".repeat(64),
            size: 128,
        });
        assert!(save_state(&cfg, &invalid).is_err());
        assert!(!root.join(STATE_FILE_NAME).exists());
    }

    #[test]
    fn interrupted_copy_backup_clears_on_first_boot_and_recovers_from_cleanup_crash() {
        // R3-3: 1) Pending Install interrupted before live rename with a COPY backup
        // MUST clear BOTH `.prev` AND `state.backup` on FIRST boot!
        let mut st = UpdateStateFile::empty("/bin/penatia-agent".into(), Some(SimFile::Old.sha()));
        st.charge_attempt(Version(0, 2, 1), Version(0, 2, 0), 1000)
            .unwrap();
        st.backup = Some(BackupMeta {
            version: "0.2.0".into(),
            sha256: SimFile::Old.sha(),
            size: SimFile::Old.size(),
        });
        st.pending = Some(PendingMeta {
            phase: PendingPhase::Install,
            from: "0.2.0".into(),
            to: "0.2.1".into(),
            sha256: SimFile::New.sha(),
            abandoned_sha256: None,
            started_at: 1000,
            deadline: 1600,
            starts: 0,
            reason: None,
        });
        let disk = SimDisk {
            live: Some(SimFile::Old),
            prev: Some(SimFile::Old),
            prev_is_copy: true, // DISTINCT-inode copy backup (`prev.ino != live.ino`)!
            backup_tmp: None,
            backup_tmp_is_copy: false,
            staged: Some(SimFile::New),
            journal: serde_json::to_string(&st).unwrap(),
            gateway_cred: "gw".into(),
            conol_cfg: "conol".into(),
        };
        let mut ops = RecordingSimOps::new(disk.clone(), 1100);
        // R4-3: Explicitly assert simulated copy has a DISTINCT inode from live!
        assert_ne!(
            ops.read_prev_image().unwrap().unwrap().ino,
            ops.read_live_image().unwrap().ino,
            "simulated copy backup MUST have distinct inode from live"
        );
        let mut st1 = st.clone();
        let out = run_boot_recovery(&mut ops, Version(0, 2, 0), &mut st1);
        assert_eq!(
            out,
            BootOutcome::Ready {
                state: UpdateState::Failed,
                subject: Some(Version(0, 2, 1)),
                code: Some(ReasonCode::Swap),
            }
        );
        assert!(
            st1.backup.is_none(),
            "first boot MUST clear stale copy backup proof"
        );
        assert!(st1.pending.is_none());
        assert!(
            ops.disk.prev.is_none(),
            "first boot MUST remove redundant copy .prev"
        );

        // 2) Replay crash during cleanup (after unlink_prev, before save_journal):
        // next boot with `.prev` already absent STILL retires stale `backup` cleanly!
        let mut ops_crash = RecordingSimOps::new(disk, 1100);
        ops_crash.fail_save = true;
        let mut st_crash = st;
        assert!(matches!(
            run_boot_recovery(&mut ops_crash, Version(0, 2, 0), &mut st_crash),
            BootOutcome::ManualRequired {
                code: ReasonCode::Io,
                ..
            }
        ));
        assert!(
            ops_crash.disk.prev.is_none(),
            ".prev was unlinked before crash"
        );
        let mut st_next = parse_journal(&ops_crash.disk.journal);
        let mut ops_next = RecordingSimOps::new(ops_crash.disk, 1150);
        let out_next = run_boot_recovery(&mut ops_next, Version(0, 2, 0), &mut st_next);
        assert_eq!(
            out_next,
            BootOutcome::Ready {
                state: UpdateState::Failed,
                subject: Some(Version(0, 2, 1)),
                code: Some(ReasonCode::Swap),
            }
        );
        assert!(st_next.backup.is_none());
        assert!(st_next.pending.is_none());
    }
}
