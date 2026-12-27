//! Atomic binary preparation, self-test, swap, probation watchdog, boot
//! recovery, and offline `--rollback`.

use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use penatia_wire::release::{
    ReasonCode, ReleaseKeys, SignedRelease, Target, UpdateState, Version, verify_artifact_reader,
    verify_manifest,
};
use rustix::fs::{self as rfs, AtFlags, FileType, Mode as RMode, OFlags};

use super::download::StagingDir;
use super::state::{
    BackupMeta, LastResult, PendingMeta, PendingPhase, UpdateStateFile, open_dir_nofollow,
    save_state, sha256_opened,
};

pub const PREV_FILE_NAME: &str = "penatia-agent.prev";
pub const SELF_TEST_TIMEOUT: Duration = Duration::from_secs(20);
const SELF_TEST_MAX_OUTPUT: usize = 4096;
const INSTALL_RESERVE_BYTES: u64 = 4 * 1024 * 1024;
const CONFIG_RESERVE_BYTES: u64 = 1024 * 1024;

pub fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

#[derive(Clone, Debug)]
pub struct InstallIdentity {
    pub install_dir: PathBuf,
    pub exe_name: String,
    pub dev: u64,
    pub ino: u64,
    pub sha256: String,
}

/// Validate ownership, permissions, non-root execution, symlink-free parent
/// chain, and writability of the install location.
pub fn inspect_install(install_path: &Path) -> Result<InstallIdentity, ReasonCode> {
    let uid = rustix::process::getuid().as_raw();
    let euid = rustix::process::geteuid().as_raw();
    if euid == 0 || uid != euid {
        return Err(ReasonCode::Unsupported);
    }
    let install_dir = install_path.parent().ok_or(ReasonCode::Unsupported)?;
    let exe_name = install_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or(ReasonCode::Unsupported)?
        .to_owned();

    let dir_fd = open_dir_nofollow(install_dir, false).map_err(|_| ReasonCode::Unsupported)?;
    let dir_meta = dir_fd.metadata().map_err(|_| ReasonCode::Io)?;
    if dir_meta.uid() != euid || (dir_meta.mode() & 0o022) != 0 {
        return Err(ReasonCode::Unsupported);
    }

    let stat =
        rfs::statat(&dir_fd, &exe_name, AtFlags::SYMLINK_NOFOLLOW).map_err(|_| ReasonCode::Io)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_uid != euid
        || (stat.st_mode & 0o7022) != 0
    {
        return Err(ReasonCode::Unsupported);
    }

    let file = File::from(
        rfs::openat(
            &dir_fd,
            &exe_name,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
            RMode::empty(),
        )
        .map_err(|_| ReasonCode::Io)?,
    );
    let meta = file.metadata().map_err(|_| ReasonCode::Io)?;
    if !meta.is_file() || meta.uid() != euid || (meta.mode() & 0o7022) != 0 {
        return Err(ReasonCode::Unsupported);
    }
    let (sha256, _size) = sha256_opened(&file).map_err(|_| ReasonCode::Io)?;

    // Verify we can open/create the private staging dir and create a temp file.
    let staging = StagingDir::open_in(install_dir).map_err(|_| ReasonCode::Io)?;
    let probe = format!(".probe-{:016x}", rand::random::<u64>());
    let probe_fd = rfs::openat(
        staging.dir_fd(),
        &probe,
        OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        RMode::RUSR | RMode::WUSR,
    )
    .map_err(|_| ReasonCode::Io)?;
    drop(probe_fd);
    let _ = rfs::unlinkat(staging.dir_fd(), &probe, AtFlags::empty());

    Ok(InstallIdentity {
        install_dir: install_dir.to_path_buf(),
        exe_name,
        dev: meta.dev(),
        ino: meta.ino(),
        sha256,
    })
}

/// Verify startup device/inode still match the on-disk live binary.
pub fn verify_live_unchanged(ident: &InstallIdentity) -> Result<(), ReasonCode> {
    let dir_fd = open_dir_nofollow(&ident.install_dir, false).map_err(|_| ReasonCode::Io)?;
    let stat = rfs::statat(&dir_fd, &ident.exe_name, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|_| ReasonCode::Io)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_dev != ident.dev
        || stat.st_ino != ident.ino
    {
        return Err(ReasonCode::Swap);
    }
    Ok(())
}

pub fn check_disk_space(
    install_dir_fd: &File,
    config_dir_fd: &File,
    artifact_size: u32,
) -> Result<(), ReasonCode> {
    let inst_vfs = rfs::fstatvfs(install_dir_fd).map_err(|_| ReasonCode::Io)?;
    let inst_avail = inst_vfs.f_bavail.saturating_mul(inst_vfs.f_frsize);
    let need_inst = u64::from(artifact_size)
        .saturating_mul(2)
        .saturating_add(INSTALL_RESERVE_BYTES);
    if inst_avail < need_inst {
        return Err(ReasonCode::Space);
    }
    let cfg_vfs = rfs::fstatvfs(config_dir_fd).map_err(|_| ReasonCode::Io)?;
    let cfg_avail = cfg_vfs.f_bavail.saturating_mul(cfg_vfs.f_frsize);
    if cfg_avail < CONFIG_RESERVE_BYTES {
        return Err(ReasonCode::Space);
    }
    Ok(())
}

/// Run `<staged> --self-test` with cleared environment, bounded output, and a
/// strict 20 s monotonic timeout, killing and reaping on failure.
pub fn run_self_test(
    staged_path: &Path,
    expected_version: Version,
    expected_target: Target,
    timeout: Duration,
) -> Result<(), ReasonCode> {
    let mut child = Command::new(staged_path)
        .arg("--self-test")
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| ReasonCode::Selftest)?;

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(ReasonCode::Timeout);
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ReasonCode::Selftest);
            }
        }
    };
    if !status.success() {
        return Err(ReasonCode::Selftest);
    }
    let mut stdout = Vec::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out
            .by_ref()
            .take((SELF_TEST_MAX_OUTPUT + 1) as u64)
            .read_to_end(&mut stdout);
    }
    let expected = format!("penatia-agent {expected_version} {expected_target}\n");
    if stdout.as_slice() != expected.as_bytes() {
        return Err(ReasonCode::Selftest);
    }
    Ok(())
}

/// Prepare a verified temporary backup `penatia-agent.prev.tmp-<rand>` in the
/// executable directory by hard link or verified copy.
pub fn prepare_backup_tmp(
    install_dir_fd: &File,
    live_name: &str,
    live_version: Version,
    force_copy: bool,
) -> Result<(String, BackupMeta), ReasonCode> {
    let live_fd = rfs::openat(
        install_dir_fd,
        live_name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
        RMode::empty(),
    )
    .map_err(|_| ReasonCode::Io)?;
    let live_file = File::from(live_fd);
    let (live_sha, live_size) = sha256_opened(&live_file).map_err(|_| ReasonCode::Io)?;
    let live_size_u32 = u32::try_from(live_size).map_err(|_| ReasonCode::Size)?;
    let tmp_name = format!("{PREV_FILE_NAME}.tmp-{:016x}", rand::random::<u64>());

    let linked = !force_copy
        && rfs::linkat(
            install_dir_fd,
            live_name,
            install_dir_fd,
            &tmp_name,
            AtFlags::empty(),
        )
        .is_ok();

    if !linked {
        let dst_fd = rfs::openat(
            install_dir_fd,
            &tmp_name,
            OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            RMode::RUSR | RMode::WUSR | RMode::XUSR,
        )
        .map_err(|_| ReasonCode::Io)?;
        let mut dst = File::from(dst_fd);
        let copy_res = (|| -> io::Result<()> {
            use std::io::Seek;
            let mut src = live_file.try_clone()?;
            src.seek(io::SeekFrom::Start(0))?;
            io::copy(&mut src, &mut dst)?;
            dst.sync_all()?;
            Ok(())
        })();
        if copy_res.is_err() {
            let _ = rfs::unlinkat(install_dir_fd, &tmp_name, AtFlags::empty());
            return Err(ReasonCode::Io);
        }
        // Verify copied bytes match live digest.
        let verify_fd = rfs::openat(
            install_dir_fd,
            &tmp_name,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
            RMode::empty(),
        )
        .map_err(|_| {
            let _ = rfs::unlinkat(install_dir_fd, &tmp_name, AtFlags::empty());
            ReasonCode::Io
        })?;
        let verify_file = File::from(verify_fd);
        let (copy_sha, copy_size) = sha256_opened(&verify_file).map_err(|_| {
            let _ = rfs::unlinkat(install_dir_fd, &tmp_name, AtFlags::empty());
            ReasonCode::Io
        })?;
        if copy_sha != live_sha || copy_size != live_size {
            let _ = rfs::unlinkat(install_dir_fd, &tmp_name, AtFlags::empty());
            return Err(ReasonCode::Io);
        }
    } else {
        let _ = install_dir_fd.sync_all();
    }

    Ok((
        tmp_name,
        BackupMeta {
            version: live_version.to_string(),
            sha256: live_sha,
            size: live_size_u32,
        },
    ))
}

pub fn cleanup_backup_tmp(install_dir_fd: &File, tmp_name: &str) {
    let _ = rfs::unlinkat(install_dir_fd, tmp_name, AtFlags::empty());
}

/// Full background verification + self-test + temp backup preparation result.
pub struct PreparedCandidate {
    pub signed: SignedRelease,
    pub staged_name: String,
    pub backup_tmp_name: String,
    pub backup_meta: BackupMeta,
}

/// Verify staged file completely, grant 0700 only after verification, run
/// `--self-test`, and prepare the temporary backup. Runs off the report loop.
pub fn verify_and_prepare_staged(
    ident: &InstallIdentity,
    keys: &ReleaseKeys,
    signed: SignedRelease,
    staged_name: String,
    current_version: Version,
    self_test_timeout: Duration,
) -> Result<PreparedCandidate, ReasonCode> {
    verify_manifest(keys, &signed).map_err(|_| ReasonCode::Sig)?;
    let staging = StagingDir::open_in(&ident.install_dir).map_err(|_| ReasonCode::Io)?;
    let ro_fd = rfs::openat(
        staging.dir_fd(),
        &staged_name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
        RMode::empty(),
    )
    .map_err(|_| ReasonCode::Io)?;
    let ro_file = File::from(ro_fd);
    verify_artifact_reader(&signed.manifest, &ro_file).map_err(|err| {
        staging.discard(&signed.manifest.sha256);
        match err {
            penatia_wire::release::ReleaseError::SizeMismatch => ReasonCode::Size,
            penatia_wire::release::ReleaseError::DigestMismatch => ReasonCode::Digest,
            penatia_wire::release::ReleaseError::InvalidExecutableFormat => ReasonCode::Format,
            _ => ReasonCode::Io,
        }
    })?;

    // Grant execute permission (0700) ONLY after complete verification.
    let staged_path = staging.path().join(&staged_name);
    ro_file
        .set_permissions(std::fs::Permissions::from_mode(0o700))
        .map_err(|_| ReasonCode::Io)?;
    ro_file.sync_all().map_err(|_| ReasonCode::Io)?;
    drop(ro_file);

    run_self_test(
        &staged_path,
        signed.manifest.version,
        signed.manifest.target,
        self_test_timeout,
    )
    .inspect_err(|_| {
        staging.discard(&signed.manifest.sha256);
    })?;

    verify_live_unchanged(ident)?;
    let install_dir_fd =
        open_dir_nofollow(&ident.install_dir, false).map_err(|_| ReasonCode::Io)?;
    let (backup_tmp_name, backup_meta) =
        prepare_backup_tmp(&install_dir_fd, &ident.exe_name, current_version, false)?;

    Ok(PreparedCandidate {
        signed,
        staged_name,
        backup_tmp_name,
        backup_meta,
    })
}

/// Short, network-free atomic commit sequence after fresh staged check passes.
pub fn commit_swap(
    ident: &InstallIdentity,
    config_dir_fd: &File,
    state: &mut UpdateStateFile,
    prepared: &PreparedCandidate,
    current_version: Version,
    now_unix: i64,
    probation_secs: i64,
) -> Result<(), ReasonCode> {
    verify_live_unchanged(ident)?;
    let install_dir_fd =
        open_dir_nofollow(&ident.install_dir, false).map_err(|_| ReasonCode::Io)?;
    let staging = StagingDir::open_in(&ident.install_dir).map_err(|_| ReasonCode::Io)?;

    // Recheck staged file digest right before commit.
    let staged_fd = rfs::openat(
        staging.dir_fd(),
        &prepared.staged_name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
        RMode::empty(),
    )
    .map_err(|_| ReasonCode::Io)?;
    let staged_file = File::from(staged_fd);
    let (staged_sha, staged_size) = sha256_opened(&staged_file).map_err(|_| ReasonCode::Io)?;
    if staged_sha != hex::encode(prepared.signed.manifest.sha256)
        || staged_size != u64::from(prepared.signed.manifest.size)
    {
        return Err(ReasonCode::Digest);
    }
    drop(staged_file);

    // 1. Durably invalidate prior backup metadata before replacing `.prev`.
    state.backup = None;
    save_state(config_dir_fd, state).map_err(|_| ReasonCode::Io)?;

    // 2. Atomically move temp backup -> `.prev` and sync install dir.
    rfs::renameat(
        &install_dir_fd,
        &prepared.backup_tmp_name,
        &install_dir_fd,
        PREV_FILE_NAME,
    )
    .map_err(|_| ReasonCode::Swap)?;
    install_dir_fd.sync_all().map_err(|_| ReasonCode::Io)?;

    // 3. Persist backup proof and install intent (`starts=0`, deadline).
    let to_str = prepared.signed.manifest.version.to_string();
    state.backup = Some(prepared.backup_meta.clone());
    state.pending = Some(PendingMeta {
        phase: PendingPhase::Install,
        from: current_version.to_string(),
        to: to_str.clone(),
        sha256: staged_sha,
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
    save_state(config_dir_fd, state).map_err(|_| ReasonCode::Io)?;

    // 4. Atomically rename staged -> live and sync both directories.
    rfs::renameat(
        staging.dir_fd(),
        &prepared.staged_name,
        &install_dir_fd,
        &ident.exe_name,
    )
    .map_err(|_| ReasonCode::Swap)?;
    let _ = staging.dir_fd().sync_all();
    install_dir_fd.sync_all().map_err(|_| ReasonCode::Io)?;
    Ok(())
}

/// Verify `.prev` against saved backup proof, journal `Restore` intent,
/// atomically rename `.prev` -> live, sync, and finalize `rolled-back`.
pub fn restore_verified_backup(
    install_dir: &Path,
    exe_name: &str,
    config_dir_fd: &File,
    state: &mut UpdateStateFile,
    abandoned_version: Version,
    reason: ReasonCode,
    now_unix: i64,
) -> Result<(), ReasonCode> {
    let backup = state.backup.clone().ok_or(ReasonCode::History)?;
    let install_dir_fd = open_dir_nofollow(install_dir, false).map_err(|_| ReasonCode::Io)?;
    let euid = rustix::process::geteuid().as_raw();

    let stat = rfs::statat(&install_dir_fd, PREV_FILE_NAME, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|_| ReasonCode::History)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_uid != euid
        || (stat.st_mode & 0o7022) != 0
    {
        return Err(ReasonCode::History);
    }
    let prev_file = File::from(
        rfs::openat(
            &install_dir_fd,
            PREV_FILE_NAME,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
            RMode::empty(),
        )
        .map_err(|_| ReasonCode::History)?,
    );
    let (prev_sha, prev_size) = sha256_opened(&prev_file).map_err(|_| ReasonCode::Io)?;
    if prev_sha != backup.sha256 || prev_size != u64::from(backup.size) {
        return Err(ReasonCode::History);
    }
    // Ensure `.prev` is executable by owner before swapping back.
    if (stat.st_mode & 0o100) == 0 {
        prev_file
            .set_permissions(std::fs::Permissions::from_mode(0o700))
            .map_err(|_| ReasonCode::Io)?;
        prev_file.sync_all().map_err(|_| ReasonCode::Io)?;
    }
    drop(prev_file);

    // Journal Restore intent with suppression BEFORE replacing live.
    state.record_failure_cooldown(abandoned_version, now_unix);
    state.pending = Some(PendingMeta {
        phase: PendingPhase::Restore,
        from: backup.version.clone(),
        to: abandoned_version.to_string(),
        sha256: backup.sha256.clone(),
        started_at: now_unix,
        deadline: now_unix,
        starts: 0,
        reason: Some(reason.as_str().to_owned()),
    });
    save_state(config_dir_fd, state).map_err(|_| ReasonCode::Io)?;

    // Atomic rename `.prev` -> live + directory sync.
    rfs::renameat(&install_dir_fd, PREV_FILE_NAME, &install_dir_fd, exe_name)
        .map_err(|_| ReasonCode::Swap)?;
    install_dir_fd.sync_all().map_err(|_| ReasonCode::Io)?;

    // Finalize journal after swap completes.
    state.pending = None;
    state.backup = None;
    state.live_sha256 = Some(backup.sha256);
    state.last = Some(LastResult {
        version: Some(abandoned_version.to_string()),
        state: UpdateState::RolledBack.as_str().to_owned(),
        code: Some(reason.as_str().to_owned()),
        at: now_unix,
    });
    save_state(config_dir_fd, state).map_err(|_| ReasonCode::Io)?;
    Ok(())
}

/// Reconcile a leftover `.prev` hard-linked to the live executable when an
/// interrupted swap left the old binary running.
pub fn reconcile_redundant_prev_link(install_dir: &Path, exe_name: &str) {
    let Ok(dir_fd) = open_dir_nofollow(install_dir, false) else {
        return;
    };
    let (Ok(live), Ok(prev)) = (
        rfs::statat(&dir_fd, exe_name, AtFlags::SYMLINK_NOFOLLOW),
        rfs::statat(&dir_fd, PREV_FILE_NAME, AtFlags::SYMLINK_NOFOLLOW),
    ) else {
        return;
    };
    if live.st_dev == prev.st_dev && live.st_ino == prev.st_ino {
        let _ = rfs::unlinkat(&dir_fd, PREV_FILE_NAME, AtFlags::empty());
        let _ = dir_fd.sync_all();
    }
}

/// Replace the current process image with `install_path` preserving argv[1..].
pub fn exec_installed(install_path: &Path, args: &[String]) -> io::Error {
    Command::new(install_path).args(args).exec()
}

/// Serializes probation confirmation vs deadline timeout vs authenticated
/// removal so at most one transition wins.
pub struct ProbationGate {
    state: Arc<(Mutex<ProbationGateState>, Condvar)>,
}

struct ProbationGateState {
    decided: bool,
    winner: Option<ProbationWinner>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbationWinner {
    Confirmed,
    TimedOut,
    Removed,
}

impl ProbationGate {
    /// Start the monotonic + wall-clock probation watchdog thread.
    /// `on_timeout` runs ONLY if the watchdog wins the mutex before confirm/removal.
    pub fn start<F>(remaining: Duration, on_timeout: F) -> Self
    where
        F: FnOnce() + Send + 'static,
    {
        let state = Arc::new((
            Mutex::new(ProbationGateState {
                decided: false,
                winner: None,
            }),
            Condvar::new(),
        ));
        let bg = Arc::clone(&state);
        let _ = std::thread::Builder::new()
            .name("probation-watchdog".into())
            .spawn(move || {
                let deadline = Instant::now() + remaining;
                let (lock, cvar) = &*bg;
                let mut guard = lock.lock().unwrap();
                while !guard.decided {
                    let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                        guard.decided = true;
                        guard.winner = Some(ProbationWinner::TimedOut);
                        drop(guard);
                        on_timeout();
                        return;
                    };
                    let (g, _) = cvar.wait_timeout(guard, left).unwrap();
                    guard = g;
                }
            });
        Self { state }
    }

    pub fn try_win(&self, winner: ProbationWinner) -> bool {
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap();
        if guard.decided {
            return false;
        }
        guard.decided = true;
        guard.winner = Some(winner);
        cvar.notify_all();
        true
    }

    #[cfg(test)]
    pub fn winner(&self) -> Option<ProbationWinner> {
        self.state.0.lock().unwrap().winner
    }
}

/// Compute remaining probation wait duration conservatively across wall-clock
/// boots (handles clock rollback by clamping to `max_probation_secs`).
pub fn remaining_probation(now_unix: i64, deadline_unix: i64, max_probation_secs: i64) -> Duration {
    if now_unix >= deadline_unix {
        return Duration::ZERO;
    }
    let diff = deadline_unix
        .saturating_sub(now_unix)
        .min(max_probation_secs.max(1));
    Duration::from_secs(diff as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::TempDir;

    #[test]
    fn probation_expires_without_any_gateway_reply() {
        // Wall-clock rollback clamped conservatively to max_probation_secs.
        assert_eq!(
            remaining_probation(1000, 1600, 600),
            Duration::from_secs(600)
        );
        assert_eq!(
            remaining_probation(500, 1600, 600),
            Duration::from_secs(600)
        );
        assert_eq!(remaining_probation(1600, 1600, 600), Duration::ZERO);
        assert_eq!(remaining_probation(1700, 1600, 600), Duration::ZERO);

        let fired = Arc::new(AtomicUsize::new(0));
        let f2 = Arc::clone(&fired);
        let gate = ProbationGate::start(Duration::from_millis(30), move || {
            f2.fetch_add(1, Ordering::SeqCst);
        });
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(fired.load(Ordering::SeqCst), 1);
        assert_eq!(gate.winner(), Some(ProbationWinner::TimedOut));
        assert!(!gate.try_win(ProbationWinner::Confirmed));
    }

    #[test]
    fn only_one_of_confirm_and_timeout_wins() {
        for _ in 0..20 {
            let fired = Arc::new(AtomicUsize::new(0));
            let f2 = Arc::clone(&fired);
            let gate = ProbationGate::start(Duration::from_millis(10), move || {
                f2.fetch_add(1, Ordering::SeqCst);
            });
            let confirmed = gate.try_win(ProbationWinner::Confirmed);
            std::thread::sleep(Duration::from_millis(40));
            let timed_out = fired.load(Ordering::SeqCst);
            assert_eq!(usize::from(confirmed) + timed_out, 1);
        }
    }

    #[test]
    fn filesystem_swap_and_restore_replay_link_and_copy_paths() {
        for force_copy in [false, true] {
            let tmp = TempDir::new().unwrap();
            let bin_dir = tmp.path().join("bin");
            let cfg_dir = tmp.path().join("cfg");
            std::fs::create_dir_all(&bin_dir).unwrap();
            std::fs::create_dir_all(&cfg_dir).unwrap();
            std::fs::set_permissions(&bin_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::set_permissions(&cfg_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

            let live_path = bin_dir.join("penatia-agent");
            let old_bytes = b"#!/bin/sh\necho old\n";
            let new_bytes = b"#!/bin/sh\necho new\n";
            std::fs::write(&live_path, old_bytes).unwrap();
            std::fs::set_permissions(&live_path, std::fs::Permissions::from_mode(0o700)).unwrap();

            let install_dir_fd = open_dir_nofollow(&bin_dir, false).unwrap();
            let cfg_dir_fd = open_dir_nofollow(&cfg_dir, false).unwrap();
            let (tmp_name, backup_meta) = prepare_backup_tmp(
                &install_dir_fd,
                "penatia-agent",
                Version(0, 2, 0),
                force_copy,
            )
            .unwrap();

            // Promote backup tmp -> .prev and atomically swap staged -> live (never patch in place!).
            rfs::renameat(&install_dir_fd, &tmp_name, &install_dir_fd, PREV_FILE_NAME).unwrap();
            let staged_path = bin_dir.join("penatia-agent.staged");
            std::fs::write(&staged_path, new_bytes).unwrap();
            std::fs::set_permissions(&staged_path, std::fs::Permissions::from_mode(0o700)).unwrap();
            rfs::renameat(
                &install_dir_fd,
                "penatia-agent.staged",
                &install_dir_fd,
                "penatia-agent",
            )
            .unwrap();

            let mut st = UpdateStateFile::empty(live_path.to_string_lossy().into_owned(), None);
            st.backup = Some(backup_meta);
            save_state(&cfg_dir_fd, &st).unwrap();

            // Verified restore puts exact old_bytes back on live_path and consumes .prev.
            restore_verified_backup(
                &bin_dir,
                "penatia-agent",
                &cfg_dir_fd,
                &mut st,
                Version(0, 2, 1),
                ReasonCode::Probation,
                1_700_000_000,
            )
            .unwrap();
            assert_eq!(std::fs::read(&live_path).unwrap(), old_bytes);
            assert!(!bin_dir.join(PREV_FILE_NAME).exists());
            assert!(st.pending.is_none());
            assert!(st.backup.is_none());
            assert!(st.is_suppressed(Version(0, 2, 1), 1_700_000_100));
        }
    }
}
