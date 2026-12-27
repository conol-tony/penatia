//! Durable update configuration, state journal (`update-state.json`),
//! failed-version suppression, and the shared finite-state recovery reducer.

use std::collections::BTreeSet;
#[cfg(test)]
use std::collections::VecDeque;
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupMeta {
    pub version: String,
    pub sha256: String,
    pub size: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingMeta {
    pub phase: PendingPhase,
    pub from: String,
    pub to: String,
    pub sha256: String,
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
    pub pending: Option<PendingMeta>,
    pub last: Option<LastResult>,
    #[serde(default)]
    pub bad: Vec<BadVersion>,
}

impl UpdateStateFile {
    pub fn empty(install_path: String, live_sha256: Option<String>) -> Self {
        Self {
            v: 1,
            install_path,
            live_sha256,
            backup: None,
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
        if let Some(ref p) = self.pending {
            if p.from.parse::<Version>().is_err()
                || p.to.parse::<Version>().is_err()
                || !penatia_wire::is_hex(&p.sha256, 64)
            {
                return Err(ReasonCode::History);
            }
            if let Some(ref r) = p.reason
                && r.parse::<ReasonCode>().is_err()
            {
                return Err(ReasonCode::History);
            }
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
                // Keep entries above the rollback floor, or still active.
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
}

/// Open an absolute directory path descriptor-relative without following symlinks.
pub fn open_dir_nofollow(path: &Path, create: bool) -> io::Result<File> {
    if !path.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let flags =
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::DIRECTORY;
    let mut dir = rfs::open("/", flags, RMode::empty())?;
    for part in path.components() {
        let name = match part {
            Component::RootDir => continue,
            Component::Normal(name) => name,
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        };
        let open = || rfs::openat(&dir, name, flags, RMode::empty());
        dir = match open() {
            Err(rustix::io::Errno::NOENT) if create => {
                rfs::mkdirat(&dir, name, RMode::RWXU)?;
                open()?
            }
            other => other?,
        };
    }
    Ok(dir.into())
}

pub fn check_private_file(file: &File, exact_mode: u32) -> io::Result<()> {
    let meta = file.metadata()?;
    if meta.uid() != rustix::process::geteuid().as_raw()
        || (meta.mode() & 0o7777) != exact_mode
        || !meta.is_file()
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

pub fn write_atomic_private(dir: &File, name: &str, bytes: &[u8]) -> io::Result<()> {
    let tmp = format!(".{name}-{:016x}.tmp", rand::random::<u64>());
    let mut file = File::from(rfs::openat(
        dir,
        &tmp,
        OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        RMode::RUSR | RMode::WUSR,
    )?);
    let res = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        rfs::renameat(dir, &tmp, dir, name)?;
        dir.sync_all()?;
        Ok(())
    })();
    if res.is_err() {
        let _ = rfs::unlinkat(dir, &tmp, AtFlags::empty());
    }
    res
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
    // Reject Cargo build directories and system package-managed locations.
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
// Shared Finite-State Recovery & Rollback Reducer (Section 8.1)
// ============================================================================

/// Pure finite-state reducer shared between runtime recovery/commit/confirm/
/// restore and the exhaustive crash-point model checker.
#[allow(dead_code)]
pub mod reducer {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
    pub enum ImageTag {
        Old,
        New,
        Higher,
        Corrupt,
        Missing,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub enum PendingKind {
        None,
        Install {
            from: ImageTag,
            to: ImageTag,
            starts: u8, // 0..=4
        },
        Restore {
            from: ImageTag,
            to: ImageTag,
            reason: ReasonCode,
        },
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub enum TimeWindow {
        BeforeDeadline,
        AtOrAfterDeadline,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub struct State {
        pub live: ImageTag,
        pub backup_file: ImageTag,
        pub backup_proof: Option<ImageTag>,
        pub staged: Option<ImageTag>,
        pub pending: PendingKind,
        pub attempts_new: u8, // 0..=3
        pub cooldown_active: bool,
        pub disabled_manual: bool,
        pub last_state: UpdateState,
        pub last_code: Option<ReasonCode>,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub enum Event {
        /// Boot recovery after acquiring lock, given current time vs probation deadline.
        Boot { clock: TimeWindow },
        /// Begin commit after self-test & fresh staged check (only when eligible).
        BeginCommit,
        /// Exec returned an error immediately after swap.
        ExecReturned,
        /// Authenticated ready + first regular report accepted before deadline.
        ConfirmReport,
        /// Probation deadline expired in-process (even with zero gateway replies).
        ProbationTimeout,
        /// Authenticated removal (`removed` or `leave`) arrived.
        Removed,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub enum Effect {
        WriteTempBackup,
        InvalidateBackupProof,
        RenameTempBackupToPrev,
        SyncInstallDir,
        JournalInstallIntent {
            from: ImageTag,
            to: ImageTag,
        },
        RenameStagedToLive,
        JournalIncrementStarts(u8),
        ExecLive,
        JournalConfirmApplied(ImageTag),
        JournalRestoreIntent {
            from: ImageTag,
            to: ImageTag,
            reason: ReasonCode,
        },
        RenamePrevToLive,
        JournalFinalizeRolledBack {
            to: ImageTag,
            reason: ReasonCode,
        },
        JournalClearPendingFailed {
            code: ReasonCode,
        },
        RemoveGatewayCredential,
        DisableManual {
            code: ReasonCode,
        },
    }

    #[allow(dead_code)]
    pub fn step(state: &State, event: Event) -> (State, Vec<Effect>) {
        if state.disabled_manual {
            return (*state, Vec::new());
        }
        match event {
            Event::Boot { clock } => step_boot(state, clock),
            Event::BeginCommit => step_begin_commit(state),
            Event::ExecReturned => step_exec_returned(state),
            Event::ConfirmReport => step_confirm(state),
            Event::ProbationTimeout => step_timeout(state),
            Event::Removed => step_removed(state),
        }
    }

    fn step_boot(state: &State, clock: TimeWindow) -> (State, Vec<Effect>) {
        let mut next = *state;
        let mut fx = Vec::new();
        match state.pending {
            PendingKind::None => (next, fx),
            PendingKind::Install { from, to, starts } => {
                if state.live == from {
                    // Swap was interrupted before staged -> live completed.
                    next.pending = PendingKind::None;
                    next.last_state = UpdateState::Failed;
                    next.last_code = Some(ReasonCode::Swap);
                    next.cooldown_active = true;
                    fx.push(Effect::JournalClearPendingFailed {
                        code: ReasonCode::Swap,
                    });
                    return (next, fx);
                }
                if state.live != to {
                    // Unexpected live image: fail closed to manual repair.
                    next.disabled_manual = true;
                    next.last_state = UpdateState::Failed;
                    next.last_code = Some(ReasonCode::History);
                    fx.push(Effect::DisableManual {
                        code: ReasonCode::History,
                    });
                    return (next, fx);
                }
                // Live matches the new candidate. Check deadline and start cap.
                if clock == TimeWindow::AtOrAfterDeadline || starts >= MAX_PROBATION_STARTS {
                    return start_restore(&next, from, to, ReasonCode::Probation);
                }
                let next_starts = starts + 1;
                next.pending = PendingKind::Install {
                    from,
                    to,
                    starts: next_starts,
                };
                next.last_state = UpdateState::Probation;
                next.last_code = None;
                fx.push(Effect::JournalIncrementStarts(next_starts));
                (next, fx)
            }
            PendingKind::Restore { from, to, reason } => {
                if state.live == from {
                    // Already back on old image (crash after rename, before journal finalize).
                    next.pending = PendingKind::None;
                    next.backup_proof = None;
                    next.last_state = UpdateState::RolledBack;
                    next.last_code = Some(reason);
                    next.cooldown_active = true;
                    fx.push(Effect::JournalFinalizeRolledBack { to, reason });
                    return (next, fx);
                }
                if state.live == to {
                    // Finish restore: verify `.prev` matches saved backup proof!
                    if state.backup_proof == Some(from) && state.backup_file == from {
                        next.live = from;
                        next.backup_file = ImageTag::Missing;
                        next.backup_proof = None;
                        next.pending = PendingKind::None;
                        next.last_state = UpdateState::RolledBack;
                        next.last_code = Some(reason);
                        next.cooldown_active = true;
                        fx.push(Effect::RenamePrevToLive);
                        fx.push(Effect::SyncInstallDir);
                        fx.push(Effect::JournalFinalizeRolledBack { to, reason });
                        fx.push(Effect::ExecLive);
                        return (next, fx);
                    }
                }
                next.disabled_manual = true;
                next.last_state = UpdateState::Failed;
                next.last_code = Some(ReasonCode::History);
                fx.push(Effect::DisableManual {
                    code: ReasonCode::History,
                });
                (next, fx)
            }
        }
    }

    fn step_begin_commit(state: &State) -> (State, Vec<Effect>) {
        if state.pending != PendingKind::None || state.cooldown_active {
            return (*state, Vec::new());
        }
        let Some(candidate) = state.staged else {
            return (*state, Vec::new());
        };
        if candidate == ImageTag::Corrupt || candidate == ImageTag::Missing {
            return (*state, Vec::new());
        }
        // Only strictly higher version (Old -> New, New -> Higher, Old -> Higher).
        let is_upgrade = matches!(
            (state.live, candidate),
            (ImageTag::Old, ImageTag::New | ImageTag::Higher) | (ImageTag::New, ImageTag::Higher)
        );
        if !is_upgrade {
            return (*state, Vec::new());
        }
        if candidate == ImageTag::New && state.attempts_new >= MAX_INSTALL_ATTEMPTS {
            return (*state, Vec::new());
        }
        let mut next = *state;
        if candidate == ImageTag::New {
            next.attempts_new += 1;
        }
        next.cooldown_active = true; // provisional 24h wait charged before swap
        next.backup_proof = Some(state.live);
        next.backup_file = state.live;
        next.pending = PendingKind::Install {
            from: state.live,
            to: candidate,
            starts: 0,
        };
        next.live = candidate;
        next.staged = None;
        next.last_state = UpdateState::Staged;
        next.last_code = None;
        let fx = vec![
            Effect::WriteTempBackup,
            Effect::InvalidateBackupProof,
            Effect::RenameTempBackupToPrev,
            Effect::SyncInstallDir,
            Effect::JournalInstallIntent {
                from: state.live,
                to: candidate,
            },
            Effect::RenameStagedToLive,
            Effect::SyncInstallDir,
            Effect::ExecLive,
        ];
        (next, fx)
    }

    fn step_exec_returned(state: &State) -> (State, Vec<Effect>) {
        let PendingKind::Install { from, to, .. } = state.pending else {
            return (*state, Vec::new());
        };
        start_restore(state, from, to, ReasonCode::Exec)
    }

    fn step_confirm(state: &State) -> (State, Vec<Effect>) {
        let PendingKind::Install { to, .. } = state.pending else {
            return (*state, Vec::new());
        };
        if state.live != to {
            return (*state, Vec::new());
        }
        let mut next = *state;
        next.pending = PendingKind::None;
        next.cooldown_active = false;
        next.last_state = UpdateState::Applied;
        next.last_code = None;
        // Backup `.prev` and `backup_proof` are retained for manual `--rollback`.
        (next, vec![Effect::JournalConfirmApplied(to)])
    }

    fn step_timeout(state: &State) -> (State, Vec<Effect>) {
        let PendingKind::Install { from, to, .. } = state.pending else {
            return (*state, Vec::new());
        };
        start_restore(state, from, to, ReasonCode::Probation)
    }

    fn step_removed(state: &State) -> (State, Vec<Effect>) {
        let mut fx = vec![Effect::RemoveGatewayCredential];
        let PendingKind::Install { from, to, .. } = state.pending else {
            return (*state, fx);
        };
        let (next, mut restore_fx) = start_restore(state, from, to, ReasonCode::Probation);
        fx.append(&mut restore_fx);
        (next, fx)
    }

    fn start_restore(
        state: &State,
        from: ImageTag,
        to: ImageTag,
        reason: ReasonCode,
    ) -> (State, Vec<Effect>) {
        let mut next = *state;
        if state.backup_proof != Some(from) || state.backup_file != from {
            next.disabled_manual = true;
            next.last_state = UpdateState::Failed;
            next.last_code = Some(ReasonCode::History);
            return (
                next,
                vec![Effect::DisableManual {
                    code: ReasonCode::History,
                }],
            );
        }
        next.pending = PendingKind::None;
        next.live = from;
        next.backup_file = ImageTag::Missing;
        next.backup_proof = None;
        next.cooldown_active = true;
        next.last_state = UpdateState::RolledBack;
        next.last_code = Some(reason);
        let fx = vec![
            Effect::JournalRestoreIntent { from, to, reason },
            Effect::RenamePrevToLive,
            Effect::SyncInstallDir,
            Effect::JournalFinalizeRolledBack { to, reason },
            Effect::ExecLive,
        ];
        (next, fx)
    }

    #[cfg(test)]
    /// Apply a sequence of effects step-by-step and emit every intermediate
    /// durable crash state (before and after every persistent effect, including
    /// both pre-sync durable outcomes when crashing before `SyncInstallDir`).
    pub fn crash_states(initial: &State, effects: &[Effect]) -> Vec<State> {
        let mut out = Vec::new();
        let mut cur = *initial;
        out.push(cur); // crash before first effect
        for &effect in effects {
            let before = cur;
            match effect {
                Effect::WriteTempBackup => {}
                Effect::InvalidateBackupProof => {
                    cur.backup_proof = None;
                }
                Effect::RenameTempBackupToPrev => {
                    cur.backup_file = cur.live;
                }
                Effect::SyncInstallDir => {
                    // Before dir sync completes, either pre-rename or post-rename could survive.
                    out.push(before);
                }
                Effect::JournalInstallIntent { from, to } => {
                    cur.backup_proof = Some(from);
                    cur.pending = PendingKind::Install {
                        from,
                        to,
                        starts: 0,
                    };
                    if to == ImageTag::New && cur.attempts_new < MAX_INSTALL_ATTEMPTS {
                        cur.attempts_new += 1;
                    }
                    cur.cooldown_active = true;
                }
                Effect::RenameStagedToLive => {
                    if let PendingKind::Install { to, .. } = cur.pending {
                        cur.live = to;
                        cur.staged = None;
                    }
                }
                Effect::JournalIncrementStarts(s) => {
                    if let PendingKind::Install { from, to, .. } = cur.pending {
                        cur.pending = PendingKind::Install {
                            from,
                            to,
                            starts: s,
                        };
                        cur.last_state = UpdateState::Probation;
                    }
                }
                Effect::ExecLive => {}
                Effect::JournalConfirmApplied(_) => {
                    cur.pending = PendingKind::None;
                    cur.cooldown_active = false;
                    cur.last_state = UpdateState::Applied;
                    cur.last_code = None;
                }
                Effect::JournalRestoreIntent { from, to, reason } => {
                    cur.pending = PendingKind::Restore { from, to, reason };
                    cur.cooldown_active = true;
                }
                Effect::RenamePrevToLive => {
                    if let PendingKind::Restore { from, .. } = cur.pending {
                        cur.live = from;
                        cur.backup_file = ImageTag::Missing;
                    }
                }
                Effect::JournalFinalizeRolledBack { reason, .. } => {
                    cur.pending = PendingKind::None;
                    cur.backup_proof = None;
                    cur.last_state = UpdateState::RolledBack;
                    cur.last_code = Some(reason);
                    cur.cooldown_active = true;
                }
                Effect::JournalClearPendingFailed { code } => {
                    cur.pending = PendingKind::None;
                    cur.last_state = UpdateState::Failed;
                    cur.last_code = Some(code);
                    cur.cooldown_active = true;
                }
                Effect::RemoveGatewayCredential => {}
                Effect::DisableManual { code } => {
                    cur.disabled_manual = true;
                    cur.last_state = UpdateState::Failed;
                    cur.last_code = Some(code);
                }
            }
            out.push(cur);
        }
        out
    }

    #[cfg(test)]
    /// Exhaustive BFS exploration over the finite state space.
    pub fn explore_all_crash_points() -> (usize, usize) {
        let initial = State {
            live: ImageTag::Old,
            backup_file: ImageTag::Missing,
            backup_proof: None,
            staged: Some(ImageTag::New),
            pending: PendingKind::None,
            attempts_new: 0,
            cooldown_active: false,
            disabled_manual: false,
            last_state: UpdateState::Idle,
            last_code: None,
        };
        let mut visited: std::collections::HashSet<State> = std::collections::HashSet::new();
        let mut queue: VecDeque<State> = VecDeque::new();
        visited.insert(initial);
        queue.push_back(initial);
        let mut transitions = 0usize;

        while let Some(st) = queue.pop_front() {
            // Core safety invariants on every reachable durable state:
            assert!(
                matches!(st.live, ImageTag::Old | ImageTag::New | ImageTag::Higher),
                "live binary became invalid: {st:?}"
            );
            assert!(
                st.attempts_new <= MAX_INSTALL_ATTEMPTS,
                "exceeded max install attempts: {st:?}"
            );
            if let PendingKind::Install { starts, .. } = st.pending {
                assert!(starts <= MAX_PROBATION_STARTS, "starts overflow: {st:?}");
            }

            let events = [
                Event::Boot {
                    clock: TimeWindow::BeforeDeadline,
                },
                Event::Boot {
                    clock: TimeWindow::AtOrAfterDeadline,
                },
                Event::BeginCommit,
                Event::ExecReturned,
                Event::ConfirmReport,
                Event::ProbationTimeout,
                Event::Removed,
            ];
            for ev in events {
                transitions += 1;
                let (next, effects) = step(&st, ev);
                assert!(
                    matches!(next.live, ImageTag::Old | ImageTag::New | ImageTag::Higher),
                    "invalid next live after {ev:?} from {st:?} -> {next:?}"
                );
                // No unverified candidate ever executes.
                if effects.contains(&Effect::ExecLive) {
                    assert!(
                        matches!(next.live, ImageTag::Old | ImageTag::New | ImageTag::Higher),
                        "attempted exec of unverified image"
                    );
                }
                // Enqueue the final state and EVERY intermediate crash state.
                for crashed in crash_states(&st, &effects)
                    .into_iter()
                    .chain(std::iter::once(next))
                {
                    assert!(
                        matches!(
                            crashed.live,
                            ImageTag::Old | ImageTag::New | ImageTag::Higher
                        ),
                        "crash state had invalid live image: {crashed:?}"
                    );
                    if visited.insert(crashed) {
                        queue.push_back(crashed);
                    }
                }
            }
            // Also explore cooldown expiry and staging a higher successor release (0.2.2).
            if st.pending == PendingKind::None && !st.disabled_manual {
                if st.cooldown_active {
                    let mut cooled = st;
                    cooled.cooldown_active = false;
                    if visited.insert(cooled) {
                        queue.push_back(cooled);
                    }
                }
                if st.staged.is_none() && st.live != ImageTag::Higher {
                    let mut with_higher = st;
                    with_higher.staged = Some(ImageTag::Higher);
                    if visited.insert(with_higher) {
                        queue.push_back(with_higher);
                    }
                }
            }
        }
        (visited.len(), transitions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    #[test]
    fn install_rollback_exhaustive_crash_points() {
        let (states, transitions) = reducer::explore_all_crash_points();
        assert!(states > 20, "expected non-trivial reachable state space");
        eprintln!(
            "install_rollback_exhaustive_crash_points: explored {states} reachable durable states across {transitions} transitions"
        );

        // Verify damaged backup/live inputs fail closed into manual mode without mutating live.
        let damaged = reducer::State {
            live: reducer::ImageTag::New,
            backup_file: reducer::ImageTag::Corrupt,
            backup_proof: Some(reducer::ImageTag::Old),
            staged: None,
            pending: reducer::PendingKind::Install {
                from: reducer::ImageTag::Old,
                to: reducer::ImageTag::New,
                starts: MAX_PROBATION_STARTS,
            },
            attempts_new: 1,
            cooldown_active: true,
            disabled_manual: false,
            last_state: UpdateState::Probation,
            last_code: None,
        };
        let (next, fx) = reducer::step(
            &damaged,
            reducer::Event::Boot {
                clock: reducer::TimeWindow::AtOrAfterDeadline,
            },
        );
        assert!(next.disabled_manual);
        assert_eq!(next.live, reducer::ImageTag::New);
        assert!(!fx.contains(&reducer::Effect::RenamePrevToLive));
    }

    #[test]
    fn corrupt_state_stays_disabled_across_restarts() {
        let tmp = TempDir::new().unwrap();
        let cfg = tmp.path().join("cfg");
        fs::create_dir_all(&cfg).unwrap();
        fs::set_permissions(&cfg, fs::Permissions::from_mode(0o700)).unwrap();
        let dir = open_dir_nofollow(&cfg, false).unwrap();

        write_atomic_private(&dir, STATE_FILE_NAME, b"{not valid json").unwrap();
        assert!(matches!(
            load_state(&dir, "/home/u/.local/bin/penatia-agent"),
            StateLoad::Corrupt
        ));
        // Evidence file is preserved untouched on disk.
        assert_eq!(
            fs::read(cfg.join(STATE_FILE_NAME)).unwrap(),
            b"{not valid json"
        );

        // Foreign install_path is ignored without modifying it.
        let other = UpdateStateFile::empty("/home/u/other/penatia-agent".into(), None);
        save_state(&dir, &other).unwrap();
        assert!(matches!(
            load_state(&dir, "/home/u/.local/bin/penatia-agent"),
            StateLoad::Foreign(_)
        ));
    }
}
