//! Atomic binary preparation, self-test, swap, probation watchdog, boot
//! recovery, and offline `--rollback`, built directly on top of [`UpdateOps`].

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use penatia_wire::release::{
    ReasonCode, ReleaseKeys, SignedRelease, Target, Version, verify_manifest,
};
use rustix::fs::{self as rfs, AtFlags, Mode as RMode, OFlags};
use sha2::{Digest, Sha256};

use super::download::{DownloadJob, StagingDir};
use super::state::{
    BackupMeta, BackupTempRecord, CommitOutcome, ImageIdentity, UpdateOps, UpdateStateFile,
    check_private_file, open_dir_nofollow_checked, run_commit_swap, run_restore_backup, save_state,
    sha256_opened,
};
pub use super::state::{PREV_FILE_NAME, is_managed_backup_tmp};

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
    pub image: ImageIdentity,
}

/// Generate a fresh managed temporary backup filename
/// (`penatia-agent.prev.tmp-<16 lowercase hex>`).
pub fn generate_backup_tmp_name() -> String {
    format!("{PREV_FILE_NAME}.tmp-{:016x}", rand::random::<u64>())
}

#[cfg(test)]
static ONE_SHOT_TMP_READ_FAULTS: std::sync::LazyLock<Mutex<std::collections::HashSet<(u64, u64)>>> =
    std::sync::LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));

#[cfg(test)]
pub fn inject_one_shot_tmp_read_fault(dev: u64, ino: u64) {
    ONE_SHOT_TMP_READ_FAULTS.lock().unwrap().insert((dev, ino));
}

#[cfg(test)]
fn take_one_shot_tmp_read_fault(meta: &std::fs::Metadata) -> io::Result<()> {
    if ONE_SHOT_TMP_READ_FAULTS
        .lock()
        .unwrap()
        .remove(&(meta.dev(), meta.ino()))
    {
        return Err(io::Error::from_raw_os_error(
            rustix::io::Errno::IO.raw_os_error(),
        ));
    }
    Ok(())
}

/// Hash an opened file in 16 KiB chunks, checking `cancel` on every chunk so
/// cancellation during reconciliation stops immediately instead of reading the
/// whole ~6 MB binary (Fable R7 note 3).
fn sha256_opened_cancellable(file: &File, cancel: &AtomicBool) -> io::Result<(String, u64)> {
    use std::io::Seek;
    let mut dup = file.try_clone()?;
    dup.seek(io::SeekFrom::Start(0))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 16 * 1024];
    let mut total = 0u64;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let n = dup.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        hasher.update(&buf[..n]);
    }
    Ok((hex::encode(hasher.finalize()), total))
}

/// Returns true iff every byte of `candidate` matches the corresponding prefix
/// of `reference` (and `candidate` is no longer than `reference`), checking
/// `cancel` on every 8 KiB chunk and propagating all I/O errors (R7-1, Fable R7 note 3).
fn file_is_prefix_of(candidate: &File, reference: &File, cancel: &AtomicBool) -> io::Result<bool> {
    use std::io::Seek;
    let mut c = candidate.try_clone()?;
    let mut r = reference.try_clone()?;
    c.seek(io::SeekFrom::Start(0))?;
    r.seek(io::SeekFrom::Start(0))?;
    let mut cbuf = [0u8; 8192];
    let mut rbuf = [0u8; 8192];
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let n = c.read(&mut cbuf)?;
        if n == 0 {
            return Ok(true);
        }
        let mut got = 0usize;
        while got < n {
            let m = r.read(&mut rbuf[got..n])?;
            if m == 0 {
                return Ok(false);
            }
            got += m;
        }
        if cbuf[..n] != rbuf[..n] {
            return Ok(false);
        }
    }
}

fn sha256_tmp_for_compare(
    tf: &File,
    #[cfg_attr(not(test), allow(unused_variables))] tmeta: &std::fs::Metadata,
    cancel: &AtomicBool,
) -> io::Result<(String, u64)> {
    #[cfg(test)]
    take_one_shot_tmp_read_fault(tmeta)?;
    sha256_opened_cancellable(tf, cancel)
}

fn file_is_prefix_of_for_compare(
    tf: &File,
    #[cfg_attr(not(test), allow(unused_variables))] tmeta: &std::fs::Metadata,
    live_file: &File,
    cancel: &AtomicBool,
) -> io::Result<bool> {
    #[cfg(test)]
    take_one_shot_tmp_read_fault(tmeta)?;
    file_is_prefix_of(tf, live_file, cancel)
}

/// Classification returned by off-thread or boot-time inspection of a recorded
/// `BackupTempRecord` (R6-1, Fable R6 follow-up A).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReconcileTmpOutcome {
    /// Target file is already absent (`ENOENT`); sync install dir and clear record.
    AlreadyAbsent,
    /// Target file is verified owned by this updater at `(dev, ino)`; O(1) recheck,
    /// unlink, sync install dir, and clear record.
    Owned { dev: u64, ino: u64 },
    /// Target file is provably foreign or an unverifiable partial copy from an
    /// older version; preserve the file untouched on disk, log its path, and
    /// drop the stale record so updates are not permanently blocked.
    Foreign,
    /// Transient I/O failure, cancellation, or live-digest mismatch where ownership
    /// cannot safely be decided; retain `st.backup_tmp` and back off.
    IoError(ReasonCode),
}

/// Inspect a recorded `BackupTempRecord` (performing any needed SHA-256 /
/// prefix content comparison so callers can run it off the report thread).
/// Never deletes files or writes the journal itself (R6-1).
pub fn inspect_recorded_backup_tmp(
    install_dir: &Path,
    exe_name: &str,
    expected_live_sha256: Option<&str>,
    rec: &BackupTempRecord,
    current_version: Version,
    cancel: &AtomicBool,
) -> ReconcileTmpOutcome {
    if cancel.load(Ordering::Acquire) {
        return ReconcileTmpOutcome::IoError(ReasonCode::Io);
    }
    if !is_managed_backup_tmp(&rec.name) {
        return ReconcileTmpOutcome::Foreign;
    }
    let dir_fd = match open_dir_nofollow_checked(install_dir, false, false) {
        Ok(fd) => fd,
        Err(_) => return ReconcileTmpOutcome::IoError(ReasonCode::Io),
    };
    let euid = rustix::process::geteuid().as_raw();
    let live_file = match rfs::openat(
        &dir_fd,
        exe_name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
        RMode::empty(),
    ) {
        Ok(fd) => File::from(fd),
        Err(_) => return ReconcileTmpOutcome::IoError(ReasonCode::Io),
    };
    let Ok(live_meta) = live_file.metadata() else {
        return ReconcileTmpOutcome::IoError(ReasonCode::Io);
    };
    if !live_meta.is_file() || live_meta.uid() != euid {
        return ReconcileTmpOutcome::IoError(ReasonCode::History);
    }
    let Ok((live_sha, live_sz)) = sha256_opened_cancellable(&live_file, cancel) else {
        return ReconcileTmpOutcome::IoError(ReasonCode::Io);
    };
    if cancel.load(Ordering::Acquire) {
        return ReconcileTmpOutcome::IoError(ReasonCode::Io);
    }
    if expected_live_sha256 != Some(live_sha.as_str()) {
        return ReconcileTmpOutcome::IoError(ReasonCode::History);
    }
    let matches_current = rec.version == current_version.to_string()
        && rec.sha256 == live_sha
        && u64::from(rec.size) == live_sz;

    match rfs::openat(
        &dir_fd,
        &rec.name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
        RMode::empty(),
    ) {
        Ok(fd) => {
            let tf = File::from(fd);
            let Ok(tmeta) = tf.metadata() else {
                return ReconcileTmpOutcome::IoError(ReasonCode::Io);
            };
            if !tmeta.is_file() || tmeta.uid() != euid {
                return ReconcileTmpOutcome::Foreign;
            }
            // R7-1: Propagate ALL comparison read/cancel I/O errors as `Err`
            // (-> `IoError`) instead of collapsing them into `Foreign`!
            let verified: io::Result<bool> = (|| {
                if matches_current {
                    match (rec.dev, rec.ino) {
                        (Some(d), Some(i)) if d == live_meta.dev() => {
                            // Same device (no reboot mount change): require exact recorded (dev, ino, size).
                            Ok(tmeta.dev() == d
                                && tmeta.ino() == i
                                && tmeta.len() == u64::from(rec.size))
                        }
                        (Some(_old_dev), Some(_old_ino)) => {
                            // Device number changed across reboot/remount (e.g. btrfs):
                            // skip hashing if current live inode already proves a hard link!
                            let same_mount = tmeta.dev() == live_meta.dev();
                            if same_mount && tmeta.ino() == live_meta.ino() {
                                Ok(true)
                            } else if same_mount && tmeta.len() == u64::from(rec.size) {
                                let (sha, sz) = sha256_tmp_for_compare(&tf, &tmeta, cancel)?;
                                Ok(sha == rec.sha256 && sz == u64::from(rec.size))
                            } else {
                                Ok(false)
                            }
                        }
                        _ => {
                            if tmeta.dev() == live_meta.dev() && tmeta.ino() == live_meta.ino() {
                                Ok(true)
                            } else if tmeta.len() <= live_sz {
                                file_is_prefix_of_for_compare(&tf, &tmeta, &live_file, cancel)
                            } else {
                                Ok(false)
                            }
                        }
                    }
                } else {
                    // Older-version backup_tmp (e.g. crash during prep followed by --rollback):
                    // complete copies matching exact recorded sha256 & size are ours;
                    // partial copies from another version or unrelated bytes can never be
                    // verified and are classified Foreign (preserved on disk, record dropped).
                    let dev_ino_ok = match (rec.dev, rec.ino) {
                        (Some(d), Some(i)) if d == live_meta.dev() => {
                            tmeta.dev() == d && tmeta.ino() == i
                        }
                        _ => tmeta.dev() == live_meta.dev(),
                    };
                    if dev_ino_ok && tmeta.len() == u64::from(rec.size) {
                        let (sha, sz) = sha256_tmp_for_compare(&tf, &tmeta, cancel)?;
                        Ok(sha == rec.sha256 && sz == u64::from(rec.size))
                    } else {
                        Ok(false)
                    }
                }
            })();
            match verified {
                Ok(true) => ReconcileTmpOutcome::Owned {
                    dev: tmeta.dev(),
                    ino: tmeta.ino(),
                },
                Ok(false) => ReconcileTmpOutcome::Foreign,
                Err(_) => ReconcileTmpOutcome::IoError(ReasonCode::Io),
            }
        }
        Err(rustix::io::Errno::NOENT) => ReconcileTmpOutcome::AlreadyAbsent,
        Err(rustix::io::Errno::LOOP) => ReconcileTmpOutcome::Foreign,
        Err(_) => ReconcileTmpOutcome::IoError(ReasonCode::Io),
    }
}

/// Synchronous boot-time / removal reconciliation for `st.backup_tmp`, built on
/// [`inspect_recorded_backup_tmp`]. Never called from the normal report loop!
///
/// Clears `st.backup_tmp` ONLY after durable deletion (`unlinkat` +
/// `dir_fd.sync_all()`), confirmed absence (`ENOENT` + `dir_fd.sync_all()`),
/// or proof that the entry is foreign/unverifiable (preserving the file
/// untouched on disk and logging its path). Retains `st.backup_tmp` and
/// returns `Err` on any transient I/O failure or live-digest mismatch.
pub fn cleanup_recorded_backup_tmp(
    install_dir: &Path,
    exe_name: &str,
    config_dir_fd: &File,
    st: &mut UpdateStateFile,
    current_version: Version,
) -> Result<(), ReasonCode> {
    let Some(rec) = st.backup_tmp.clone() else {
        return Ok(());
    };
    if st.bad.is_empty() {
        return Ok(());
    }
    let never_cancel = AtomicBool::new(false);
    match inspect_recorded_backup_tmp(
        install_dir,
        exe_name,
        st.live_sha256.as_deref(),
        &rec,
        current_version,
        &never_cancel,
    ) {
        ReconcileTmpOutcome::AlreadyAbsent => {
            let dir_fd =
                open_dir_nofollow_checked(install_dir, false, false).map_err(|_| ReasonCode::Io)?;
            dir_fd.sync_all().map_err(|_| ReasonCode::Io)?;
            st.backup_tmp = None;
            save_state(config_dir_fd, st).map_err(|_| ReasonCode::Io)?;
            Ok(())
        }
        ReconcileTmpOutcome::Owned { dev, ino } => {
            let dir_fd =
                open_dir_nofollow_checked(install_dir, false, false).map_err(|_| ReasonCode::Io)?;
            if cleanup_verified_backup_tmp(&dir_fd, &rec.name, dev, ino)? {
                st.backup_tmp = None;
                save_state(config_dir_fd, st).map_err(|_| ReasonCode::Io)?;
                Ok(())
            } else {
                Err(ReasonCode::Io)
            }
        }
        ReconcileTmpOutcome::Foreign => {
            eprintln!(
                "Preserving unverified file {} and clearing stale backup_tmp record",
                install_dir.join(&rec.name).display()
            );
            st.backup_tmp = None;
            save_state(config_dir_fd, st).map_err(|_| ReasonCode::Io)?;
            Ok(())
        }
        ReconcileTmpOutcome::IoError(code) => Err(code),
    }
}

/// O(1) non-hashing cleanup for the report thread (after a failed or cancelled
/// Phase 2 preparation). Performs ZERO file reads or SHA-256 hashing!
///
/// Returns `Ok(true)` iff the temporary file is durably confirmed absent
/// (`ENOENT` + `dir_fd.sync_all()`, OR O(1) metadata match on recorded
/// `(dev, ino)` or live hard-link `(dev, ino)` + `unlinkat` + `dir_fd.sync_all()`).
/// Returns `Ok(false)` when content hashing is required (leaving `st.backup_tmp`
/// intact for the off-thread reconciliation worker), or `Err(ReasonCode::Io)` on
/// open/stat/unlink/sync failure (R6-1).
pub fn cleanup_backup_tmp_fast_o1(
    install_dir_fd: &File,
    live_image: &ImageIdentity,
    rec: &BackupTempRecord,
) -> Result<bool, ReasonCode> {
    if !is_managed_backup_tmp(&rec.name) {
        return Ok(false);
    }
    let fd = match rfs::openat(
        install_dir_fd,
        &rec.name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
        RMode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => {
            install_dir_fd.sync_all().map_err(|_| ReasonCode::Io)?;
            return Ok(true);
        }
        Err(_) => return Err(ReasonCode::Io),
    };
    let f = File::from(fd);
    let meta = f.metadata().map_err(|_| ReasonCode::Io)?;
    if !meta.is_file() {
        return Ok(false);
    }
    let matches_fast = match (rec.dev, rec.ino) {
        (Some(d), Some(i)) => {
            meta.dev() == d && meta.ino() == i && meta.len() == u64::from(rec.size)
        }
        _ => meta.dev() == live_image.dev && meta.ino() == live_image.ino,
    };
    if !matches_fast {
        return Ok(false);
    }
    rfs::unlinkat(install_dir_fd, &rec.name, AtFlags::empty()).map_err(|_| ReasonCode::Io)?;
    install_dir_fd.sync_all().map_err(|_| ReasonCode::Io)?;
    Ok(true)
}

/// Remove a specific temporary backup file ONLY if its opened `(dev, ino)`
/// still matches the handle created by this updater.
///
/// Returns `Ok(true)` iff the temporary file is durably confirmed absent
/// (`ENOENT` + `dir_fd.sync_all()`, OR verified + `unlinkat` + `dir_fd.sync_all()`).
/// Returns `Ok(false)` if an unrelated file occupies the path (not unlinked).
/// Returns `Err(ReasonCode::Io)` on any open/stat/unlink/sync failure so callers
/// RETAIN `st.backup_tmp` for future recovery (R5-1).
pub fn cleanup_verified_backup_tmp(
    install_dir_fd: &File,
    tmp_name: &str,
    expected_dev: u64,
    expected_ino: u64,
) -> Result<bool, ReasonCode> {
    if !is_managed_backup_tmp(tmp_name) {
        return Ok(false);
    }
    let fd = match rfs::openat(
        install_dir_fd,
        tmp_name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
        RMode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => {
            install_dir_fd.sync_all().map_err(|_| ReasonCode::Io)?;
            return Ok(true);
        }
        Err(_) => return Err(ReasonCode::Io),
    };
    let f = File::from(fd);
    let meta = f.metadata().map_err(|_| ReasonCode::Io)?;
    if !meta.is_file() || meta.dev() != expected_dev || meta.ino() != expected_ino {
        return Ok(false);
    }
    rfs::unlinkat(install_dir_fd, tmp_name, AtFlags::empty()).map_err(|_| ReasonCode::Io)?;
    install_dir_fd.sync_all().map_err(|_| ReasonCode::Io)?;
    Ok(true)
}

/// Check if any component of `abs` (ancestors or leaf) is a symlink.
fn path_has_any_symlink(abs: &Path) -> bool {
    let mut cur = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::RootDir => cur.push("/"),
            Component::Normal(part) => {
                cur.push(part);
                match std::fs::symlink_metadata(&cur) {
                    Ok(meta) if meta.file_type().is_symlink() => return true,
                    Ok(_) => {}
                    Err(_) => return true,
                }
            }
            Component::CurDir => {}
            _ => return true,
        }
    }
    false
}

/// Check whether `argv0` (direct path OR bare name resolved through `PATH`)
/// launches via any symlink, or cannot be established (R2-5).
pub fn invoked_via_symlink_with_path(argv0: Option<&Path>, path_env: Option<&OsStr>) -> bool {
    let Some(raw) = argv0 else {
        return true;
    };
    if raw.as_os_str().is_empty() {
        return true;
    }
    let candidate = if raw.components().count() > 1 {
        if raw.is_absolute() {
            raw.to_path_buf()
        } else if let Ok(cwd) = std::env::current_dir() {
            cwd.join(raw)
        } else {
            return true;
        }
    } else {
        // Bare command name: resolve against PATH directories in order and
        // inspect the first matching entry (including symlinks!).
        let Some(path_val) = path_env else {
            return true;
        };
        let mut found = None;
        for dir in std::env::split_paths(path_val) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let abs_dir = if dir.is_absolute() {
                dir
            } else if let Ok(cwd) = std::env::current_dir() {
                cwd.join(dir)
            } else {
                continue;
            };
            let cand = abs_dir.join(raw);
            if std::fs::symlink_metadata(&cand).is_ok() {
                found = Some(cand);
                break;
            }
        }
        let Some(cand) = found else {
            return true;
        };
        cand
    };
    path_has_any_symlink(&candidate)
}

fn invoked_via_symlink(argv0: Option<&Path>) -> bool {
    let path_env = std::env::var_os("PATH");
    invoked_via_symlink_with_path(argv0, path_env.as_deref())
}

/// Reconcile a provably redundant `.prev` backup left by a crash AFTER
/// promoting temp backup -> `.prev` and BEFORE recording install intent (R2-6, R3-2).
///
/// Requires a loaded journal matching this managed install path (`st`) and
/// verified ownership evidence (charged attempt history + live SHA-256 match)
/// so an unrelated file or second hard link on an untracked/ineligible install
/// is NEVER touched!
pub fn reconcile_interrupted_backup_before_eligibility(
    install_dir: &Path,
    exe_name: &str,
    config_dir_fd: &File,
    st: &mut UpdateStateFile,
    current_version: Version,
) -> Result<(), ReasonCode> {
    if st.pending.is_some() {
        return Ok(());
    }
    // First reconcile any explicitly recorded temporary backup file (R4-2),
    // which may also hold an extra hard link on `live` if interrupted before
    // `rename(backup_tmp, .prev)`.
    cleanup_recorded_backup_tmp(install_dir, exe_name, config_dir_fd, st, current_version)?;

    let dir_fd = match open_dir_nofollow_checked(install_dir, false, false) {
        Ok(fd) => fd,
        Err(_) => return Ok(()),
    };
    let euid = rustix::process::geteuid().as_raw();
    let live_file = match rfs::openat(
        &dir_fd,
        exe_name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
        RMode::empty(),
    ) {
        Ok(fd) => File::from(fd),
        Err(_) => return Ok(()),
    };
    let Ok(live_meta) = live_file.metadata() else {
        return Ok(());
    };
    if !live_meta.is_file() || live_meta.uid() != euid {
        return Ok(());
    }
    let Ok((live_sha, live_sz)) = sha256_opened(&live_file) else {
        return Ok(());
    };
    // Require journal live_sha256 proof to match the running executable!
    if st.live_sha256.as_deref() != Some(live_sha.as_str()) {
        return Ok(());
    }

    let prev_file = match rfs::openat(
        &dir_fd,
        PREV_FILE_NAME,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
        RMode::empty(),
    ) {
        Ok(fd) => Some(File::from(fd)),
        Err(rustix::io::Errno::NOENT) => None,
        Err(_) => return Ok(()),
    };

    // Case 1: hard-link OR copy backup interrupted between backup promotion (step 2)
    // and install intent (step 3): `backup = None, pending = None`, charged attempt
    // exists in `st.bad`, and `.prev` is either hard-linked to `live` OR an exact
    // byte-for-byte copy of `live` matching `st.live_sha256`!
    if st.backup.is_none()
        && !st.bad.is_empty()
        && let Some(ref pf) = prev_file
        && let Ok(prev_meta) = pf.metadata()
        && prev_meta.is_file()
        && prev_meta.uid() == euid
    {
        let is_same_inode =
            live_meta.dev() == prev_meta.dev() && live_meta.ino() == prev_meta.ino();
        let is_exact_copy = !is_same_inode
            && prev_meta.len() == live_sz
            && sha256_opened(pf).is_ok_and(|(sha, sz)| sha == live_sha && sz == live_sz);
        if is_same_inode || is_exact_copy {
            rfs::unlinkat(&dir_fd, PREV_FILE_NAME, AtFlags::empty()).map_err(|_| ReasonCode::Io)?;
            dir_fd.sync_all().map_err(|_| ReasonCode::Io)?;
            return Ok(());
        }
    }

    // Case 2: copy-backup or stale same-version backup proof matching live bytes
    // exactly (including when `.prev` was already unlinked before a crash!).
    if let Some(ref backup) = st.backup
        && backup.version == current_version.to_string()
        && live_sha == backup.sha256
    {
        if let Some(ref pf) = prev_file
            && let Ok(prev_meta) = pf.metadata()
            && prev_meta.is_file()
            && prev_meta.uid() == euid
            && let Ok((prev_sha, prev_sz)) = sha256_opened(pf)
            && prev_sha == backup.sha256
            && prev_sz == u64::from(backup.size)
        {
            rfs::unlinkat(&dir_fd, PREV_FILE_NAME, AtFlags::empty()).map_err(|_| ReasonCode::Io)?;
            dir_fd.sync_all().map_err(|_| ReasonCode::Io)?;
        }
        st.backup = None;
        save_state(config_dir_fd, st).map_err(|_| ReasonCode::Io)?;
    }
    Ok(())
}

/// Pure read-only validation of ownership, permissions, non-root execution,
/// symlink-free ancestor chain, launcher path (including bare-name PATH
/// symlinks), and single hard link. Performs ZERO writes (safe for `--update-status`).
pub fn inspect_install_readonly(
    install_path: &Path,
    argv0: Option<&Path>,
) -> Result<InstallIdentity, ReasonCode> {
    if invoked_via_symlink(argv0) {
        return Err(ReasonCode::Unsupported);
    }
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

    let dir_fd = open_dir_nofollow_checked(install_dir, false, false)
        .map_err(|_| ReasonCode::Unsupported)?;
    let dir_meta = dir_fd.metadata().map_err(|_| ReasonCode::Io)?;
    if dir_meta.uid() != euid || (dir_meta.mode() & 0o022) != 0 {
        return Err(ReasonCode::Unsupported);
    }

    let file = File::from(
        rfs::openat(
            &dir_fd,
            &exe_name,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
            RMode::empty(),
        )
        .map_err(|_| ReasonCode::Unsupported)?,
    );
    let meta = file.metadata().map_err(|_| ReasonCode::Io)?;
    if !meta.is_file() || meta.uid() != euid || (meta.mode() & 0o7022) != 0 || meta.nlink() != 1 {
        return Err(ReasonCode::Unsupported);
    }
    let (sha256, size) = sha256_opened(&file).map_err(|_| ReasonCode::Io)?;

    Ok(InstallIdentity {
        install_dir: install_dir.to_path_buf(),
        exe_name,
        image: ImageIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
            size,
            sha256,
            nlink: meta.nlink(),
        },
    })
}

/// Active write probe run ONLY when automatic updates are enabled at runtime
/// (never during `--update-status`). Verifies the private staging directory
/// lives on the same filesystem (`dev`) and can create/unlink files.
pub fn probe_install_writable(ident: &InstallIdentity) -> Result<(), ReasonCode> {
    let staging = StagingDir::open_in(&ident.install_dir).map_err(|_| ReasonCode::Io)?;
    let staging_dev = staging.dev().map_err(|_| ReasonCode::Io)?;
    if staging_dev != ident.image.dev {
        return Err(ReasonCode::Unsupported);
    }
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
    Ok(())
}

/// Open and validate an executable through a trusted directory handle,
/// computing its SHA-256 and portable `MetadataExt` (`u64`) identity.
pub fn read_image_at(dir_fd: &File, name: &str) -> Result<ImageIdentity, ReasonCode> {
    let euid = rustix::process::geteuid().as_raw();
    let file = File::from(
        rfs::openat(
            dir_fd,
            name,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
            RMode::empty(),
        )
        .map_err(|_| ReasonCode::Io)?,
    );
    let meta = file.metadata().map_err(|_| ReasonCode::Io)?;
    if !meta.is_file() || meta.uid() != euid || (meta.mode() & 0o7022) != 0 {
        return Err(ReasonCode::History);
    }
    let (sha256, size) = sha256_opened(&file).map_err(|_| ReasonCode::Io)?;
    Ok(ImageIdentity {
        dev: meta.dev(),
        ino: meta.ino(),
        size,
        sha256,
        nlink: meta.nlink(),
    })
}

/// O(1) identity check that `name` inside `dir_fd` still refers to the exact
/// opened `expected` image `(dev, ino, size, uid, mode)` without re-hashing.
pub fn check_image_identity_at(
    dir_fd: &File,
    name: &str,
    expected: &ImageIdentity,
) -> Result<(), ReasonCode> {
    let euid = rustix::process::geteuid().as_raw();
    let file = File::from(
        rfs::openat(
            dir_fd,
            name,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
            RMode::empty(),
        )
        .map_err(|_| ReasonCode::Swap)?,
    );
    let meta = file.metadata().map_err(|_| ReasonCode::Io)?;
    if !meta.is_file()
        || meta.uid() != euid
        || (meta.mode() & 0o7022) != 0
        || meta.dev() != expected.dev
        || meta.ino() != expected.ino
        || meta.len() != expected.size
    {
        return Err(ReasonCode::Swap);
    }
    Ok(())
}

/// Verify startup device/inode/size still match the on-disk live binary using
/// portable `MetadataExt` (`u64` on both Linux and macOS).
pub fn verify_live_unchanged(ident: &InstallIdentity) -> Result<(), ReasonCode> {
    let dir_fd =
        open_dir_nofollow_checked(&ident.install_dir, false, false).map_err(|_| ReasonCode::Io)?;
    check_image_identity_at(&dir_fd, &ident.exe_name, &ident.image)
}

/// Check free space for both the incoming binary and a full copy backup when
/// the existing binary is larger.
pub fn check_disk_space(
    install_dir_fd: &File,
    config_dir_fd: &File,
    incoming_size: u32,
    live_size: u64,
) -> Result<(), ReasonCode> {
    let inst_vfs = rfs::fstatvfs(install_dir_fd).map_err(|_| ReasonCode::Io)?;
    let inst_avail = inst_vfs.f_bavail.saturating_mul(inst_vfs.f_frsize);
    let need_inst = u64::from(incoming_size)
        .saturating_add(live_size.max(u64::from(incoming_size)))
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

/// Real filesystem + wall-clock implementation of [`UpdateOps`] using trusted
/// directory descriptors.
pub struct RealOps<'a> {
    install_dir_fd: File,
    staging_dir_fd: Option<File>,
    config_dir_fd: &'a File,
    exe_name: String,
}

impl<'a> RealOps<'a> {
    pub fn open(
        install_dir: &Path,
        exe_name: &str,
        config_dir_fd: &'a File,
        open_staging: bool,
    ) -> Result<Self, ReasonCode> {
        let install_dir_fd =
            open_dir_nofollow_checked(install_dir, false, false).map_err(|_| ReasonCode::Io)?;
        let staging_dir_fd = if open_staging {
            let staging = StagingDir::open_existing_in(install_dir).map_err(|_| ReasonCode::Io)?;
            let inst_dev = install_dir_fd.metadata().map_err(|_| ReasonCode::Io)?.dev();
            let stg_dev = staging.dev().map_err(|_| ReasonCode::Io)?;
            if inst_dev != stg_dev {
                return Err(ReasonCode::Unsupported);
            }
            Some(staging.dir_fd().try_clone().map_err(|_| ReasonCode::Io)?)
        } else {
            None
        };
        Ok(Self {
            install_dir_fd,
            staging_dir_fd,
            config_dir_fd,
            exe_name: exe_name.to_owned(),
        })
    }
}

impl UpdateOps for RealOps<'_> {
    fn now_unix(&self) -> i64 {
        unix_now_secs()
    }

    fn read_live_image(&self) -> Result<ImageIdentity, ReasonCode> {
        read_image_at(&self.install_dir_fd, &self.exe_name)
    }

    fn check_live_matches(&self, expected: &ImageIdentity) -> Result<(), ReasonCode> {
        check_image_identity_at(&self.install_dir_fd, &self.exe_name, expected)
    }

    fn read_prev_image(&self) -> Result<Option<ImageIdentity>, ReasonCode> {
        let euid = rustix::process::geteuid().as_raw();
        let file = match rfs::openat(
            &self.install_dir_fd,
            PREV_FILE_NAME,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
            RMode::empty(),
        ) {
            Ok(fd) => File::from(fd),
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(_) => return Err(ReasonCode::History),
        };
        let meta = file.metadata().map_err(|_| ReasonCode::Io)?;
        if !meta.is_file() || meta.uid() != euid || (meta.mode() & 0o7022) != 0 {
            return Err(ReasonCode::History);
        }
        let (sha256, size) = sha256_opened(&file).map_err(|_| ReasonCode::Io)?;
        Ok(Some(ImageIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
            size,
            sha256,
            nlink: meta.nlink(),
        }))
    }

    fn check_staged_matches(
        &self,
        staged_name: &str,
        expected_dev: u64,
        expected_ino: u64,
        expected_size: u32,
        _expected_sha256: &str,
    ) -> Result<(), ReasonCode> {
        let staging_fd = self.staging_dir_fd.as_ref().ok_or(ReasonCode::Io)?;
        let file = File::from(
            rfs::openat(
                staging_fd,
                staged_name,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
                RMode::empty(),
            )
            .map_err(|_| ReasonCode::Io)?,
        );
        check_private_file(&file, 0o700).map_err(|_| ReasonCode::Digest)?;
        let meta = file.metadata().map_err(|_| ReasonCode::Io)?;
        // O(1) fd identity check against the STILL-OPEN original verified file
        // held by PreparedCandidate (preventing inode recycling and rejecting
        // any same-size file replacement!).
        if meta.dev() != expected_dev
            || meta.ino() != expected_ino
            || meta.len() != u64::from(expected_size)
        {
            return Err(ReasonCode::Digest);
        }
        Ok(())
    }

    fn check_backup_tmp_matches(
        &self,
        tmp_name: &str,
        expected_dev: u64,
        expected_ino: u64,
        expected_meta: &BackupMeta,
    ) -> Result<(), ReasonCode> {
        let file = File::from(
            rfs::openat(
                &self.install_dir_fd,
                tmp_name,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
                RMode::empty(),
            )
            .map_err(|_| ReasonCode::History)?,
        );
        let meta = file.metadata().map_err(|_| ReasonCode::Io)?;
        let euid = rustix::process::geteuid().as_raw();
        // Exact (dev, ino, size) check against the STILL-OPEN verified backup
        // handle rejects same-size file replacement before `.prev` promotion!
        if !meta.is_file()
            || meta.uid() != euid
            || (meta.mode() & 0o7022) != 0
            || meta.dev() != expected_dev
            || meta.ino() != expected_ino
            || meta.len() != u64::from(expected_meta.size)
        {
            return Err(ReasonCode::History);
        }
        Ok(())
    }

    fn save_journal(&mut self, state: &UpdateStateFile) -> Result<(), ReasonCode> {
        save_state(self.config_dir_fd, state).map_err(|_| ReasonCode::Io)
    }

    fn rename_backup_tmp_to_prev(&mut self, tmp_name: &str) -> Result<(), ReasonCode> {
        rfs::renameat(
            &self.install_dir_fd,
            tmp_name,
            &self.install_dir_fd,
            PREV_FILE_NAME,
        )
        .map_err(|_| ReasonCode::Swap)
    }

    fn rename_staged_to_live(&mut self, staged_name: &str) -> Result<(), ReasonCode> {
        let staging_fd = self.staging_dir_fd.as_ref().ok_or(ReasonCode::Io)?;
        rfs::renameat(
            staging_fd,
            staged_name,
            &self.install_dir_fd,
            &self.exe_name,
        )
        .map_err(|_| ReasonCode::Swap)
    }

    fn ensure_prev_executable(&mut self) -> Result<(), ReasonCode> {
        let file = File::from(
            rfs::openat(
                &self.install_dir_fd,
                PREV_FILE_NAME,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
                RMode::empty(),
            )
            .map_err(|_| ReasonCode::History)?,
        );
        let meta = file.metadata().map_err(|_| ReasonCode::Io)?;
        if (meta.mode() & 0o100) == 0 {
            file.set_permissions(std::fs::Permissions::from_mode(0o700))
                .map_err(|_| ReasonCode::Io)?;
            file.sync_all().map_err(|_| ReasonCode::Io)?;
        }
        Ok(())
    }

    fn rename_prev_to_live(&mut self) -> Result<(), ReasonCode> {
        rfs::renameat(
            &self.install_dir_fd,
            PREV_FILE_NAME,
            &self.install_dir_fd,
            &self.exe_name,
        )
        .map_err(|_| ReasonCode::Swap)
    }

    fn unlink_prev(&mut self) -> Result<(), ReasonCode> {
        rfs::unlinkat(&self.install_dir_fd, PREV_FILE_NAME, AtFlags::empty())
            .map_err(|_| ReasonCode::Io)
    }

    fn sync_install_dir(&mut self) -> Result<(), ReasonCode> {
        self.install_dir_fd.sync_all().map_err(|_| ReasonCode::Io)
    }

    fn sync_staging_dir(&mut self) -> Result<(), ReasonCode> {
        if let Some(ref stg) = self.staging_dir_fd {
            stg.sync_all().map_err(|_| ReasonCode::Io)?;
        }
        Ok(())
    }
}

/// Run `<staged> --self-test` with cleared environment, bounded output read
/// under the SAME strict monotonic deadline (even if a descendant inherits
/// stdout), and cooperative cancellation (for removal/shutdown).
pub fn run_self_test(
    staged_path: &Path,
    expected_version: Version,
    expected_target: Target,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<(), ReasonCode> {
    let mut child = Command::new(staged_path)
        .arg("--self-test")
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| ReasonCode::Selftest)?;

    let (out_tx, out_rx) = std::sync::mpsc::channel();
    if let Some(mut out) = child.stdout.take() {
        let _ = std::thread::Builder::new()
            .name("selftest-stdout".into())
            .spawn(move || {
                let mut buf = Vec::new();
                let _ = out
                    .by_ref()
                    .take((SELF_TEST_MAX_OUTPUT + 1) as u64)
                    .read_to_end(&mut buf);
                let _ = out_tx.send(buf);
            });
    }

    let deadline = Instant::now() + timeout;
    let status = loop {
        if cancel.load(Ordering::Acquire) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ReasonCode::Gone);
        }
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
    let rem = deadline
        .checked_duration_since(Instant::now())
        .unwrap_or(Duration::from_millis(10));
    let stdout = match out_rx.recv_timeout(rem) {
        Ok(bytes) => bytes,
        Err(_) => return Err(ReasonCode::Timeout),
    };
    let expected = format!("penatia-agent {expected_version} {expected_target}\n");
    if stdout.as_slice() != expected.as_bytes() {
        return Err(ReasonCode::Selftest);
    }
    Ok(())
}

/// Verified temporary backup with its original read-only descriptor held open
/// so its `(dev, ino)` cannot be recycled before promotion to `.prev`.
pub struct VerifiedBackupTmp {
    pub tmp_name: String,
    pub file: File,
    pub dev: u64,
    pub ino: u64,
    pub meta: BackupMeta,
}

/// Prepare a verified temporary backup at the pre-recorded `tmp_name`
/// (`penatia-agent.prev.tmp-<rand>`) in the executable directory by hard link
/// or verified copy, confirming the opened live binary still matches
/// `expected_live` and returning the open verified handle (R2-4, R4-2).
pub fn prepare_backup_tmp(
    install_dir_fd: &File,
    live_name: &str,
    tmp_name: &str,
    expected_live: &ImageIdentity,
    live_version: Version,
    force_copy: bool,
) -> Result<VerifiedBackupTmp, ReasonCode> {
    if !is_managed_backup_tmp(tmp_name) {
        return Err(ReasonCode::Io);
    }
    let live_fd = rfs::openat(
        install_dir_fd,
        live_name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
        RMode::empty(),
    )
    .map_err(|_| ReasonCode::Io)?;
    let live_file = File::from(live_fd);
    let live_meta = live_file.metadata().map_err(|_| ReasonCode::Io)?;
    if !live_meta.is_file()
        || live_meta.dev() != expected_live.dev
        || live_meta.ino() != expected_live.ino
    {
        return Err(ReasonCode::Swap);
    }
    let (live_sha, live_size) = sha256_opened(&live_file).map_err(|_| ReasonCode::Io)?;
    if live_sha != expected_live.sha256 || live_size != expected_live.size {
        return Err(ReasonCode::Swap);
    }
    let live_size_u32 = u32::try_from(live_size).map_err(|_| ReasonCode::Size)?;
    let tmp_name = tmp_name.to_owned();

    let linked = !force_copy
        && rfs::linkat(
            install_dir_fd,
            live_name,
            install_dir_fd,
            &tmp_name,
            AtFlags::empty(),
        )
        .is_ok();

    let (tmp_file, tmp_dev, tmp_ino) = if !linked {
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
        let vmeta = verify_file.metadata().map_err(|_| {
            let _ = rfs::unlinkat(install_dir_fd, &tmp_name, AtFlags::empty());
            ReasonCode::Io
        })?;
        if copy_sha != live_sha || copy_size != live_size {
            let _ = rfs::unlinkat(install_dir_fd, &tmp_name, AtFlags::empty());
            return Err(ReasonCode::Io);
        }
        (verify_file, vmeta.dev(), vmeta.ino())
    } else {
        let stat_tmp = rfs::openat(
            install_dir_fd,
            &tmp_name,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
            RMode::empty(),
        )
        .map_err(|_| {
            let _ = rfs::unlinkat(install_dir_fd, &tmp_name, AtFlags::empty());
            ReasonCode::Io
        })?;
        let tmp_file = File::from(stat_tmp);
        let tmp_meta = tmp_file.metadata().map_err(|_| {
            let _ = rfs::unlinkat(install_dir_fd, &tmp_name, AtFlags::empty());
            ReasonCode::Io
        })?;
        if tmp_meta.dev() != expected_live.dev || tmp_meta.ino() != expected_live.ino {
            let _ = rfs::unlinkat(install_dir_fd, &tmp_name, AtFlags::empty());
            return Err(ReasonCode::Swap);
        }
        (tmp_file, tmp_meta.dev(), tmp_meta.ino())
    };
    install_dir_fd.sync_all().map_err(|_| {
        let _ = rfs::unlinkat(install_dir_fd, &tmp_name, AtFlags::empty());
        ReasonCode::Io
    })?;

    Ok(VerifiedBackupTmp {
        tmp_name,
        file: tmp_file,
        dev: tmp_dev,
        ino: tmp_ino,
        meta: BackupMeta {
            version: live_version.to_string(),
            sha256: live_sha,
            size: live_size_u32,
        },
    })
}

/// Output of Phase 1 (artifact verification ONLY — runs BEFORE charging any
/// lifetime install attempt so corrupt downloads never consume attempts, R2-3!).
/// Carries the original verified read-only `File` descriptor (R2-4!).
pub struct VerifiedStaged {
    pub signed: SignedRelease,
    pub staged_name: String,
    pub staged_file: File,
    pub image: ImageIdentity,
}

/// Phase 1 worker: sync completed partial, verify signature + SHA-256 + ELF/Mach-O
/// header in a single streaming pass, keeping the verified descriptor open.
pub fn verify_completed_staged(
    ident: &InstallIdentity,
    keys: &ReleaseKeys,
    signed: SignedRelease,
    partial_file: File,
    staged_name: String,
    cancel: &AtomicBool,
) -> Result<VerifiedStaged, ReasonCode> {
    if cancel.load(Ordering::Acquire) {
        return Err(ReasonCode::Gone);
    }
    verify_manifest(keys, &signed).map_err(|_| ReasonCode::Sig)?;
    let staging = StagingDir::open_existing_in(&ident.install_dir).map_err(|_| ReasonCode::Io)?;
    let (staged_file, staged_name, image) = DownloadJob::sync_and_verify_completed(
        partial_file,
        staged_name,
        &signed.manifest,
        &staging,
    )?;
    if cancel.load(Ordering::Acquire) {
        staging.discard(&signed.manifest.sha256);
        return Err(ReasonCode::Gone);
    }
    Ok(VerifiedStaged {
        signed,
        staged_name,
        staged_file,
        image,
    })
}

/// Full Phase 2 preparation result (carries BOTH still-open verified handles so
/// neither inode can be recycled before atomic rename!).
pub struct PreparedCandidate {
    pub signed: SignedRelease,
    pub staged_name: String,
    pub _staged_file: File,
    pub staged_dev: u64,
    pub staged_ino: u64,
    pub backup_tmp_name: String,
    pub _backup_tmp_file: File,
    pub backup_tmp_dev: u64,
    pub backup_tmp_ino: u64,
    pub backup_meta: BackupMeta,
    pub job_id: u64,
}

/// Phase 2 worker (runs ONLY AFTER charging the install attempt): operates on
/// the ORIGINAL verified descriptor `verified.staged_file` (never re-opening
/// by unverified filename), grants `0700`, validates path->inode before and
/// after `--self-test`, and prepares the verified temporary backup (R2-4).
pub fn prepare_verified_staged(
    ident: &InstallIdentity,
    verified: VerifiedStaged,
    backup_tmp_name: &str,
    current_version: Version,
    self_test_timeout: Duration,
    job_id: u64,
    cancel: &AtomicBool,
) -> Result<PreparedCandidate, ReasonCode> {
    if cancel.load(Ordering::Acquire) {
        return Err(ReasonCode::Gone);
    }
    let staging = StagingDir::open_existing_in(&ident.install_dir).map_err(|_| ReasonCode::Io)?;
    let VerifiedStaged {
        signed,
        staged_name,
        staged_file,
        image,
    } = verified;

    // Grant execute permission (0700) directly on the ORIGINAL verified fd.
    check_private_file(&staged_file, 0o600).map_err(|_| ReasonCode::Digest)?;
    staged_file
        .set_permissions(std::fs::Permissions::from_mode(0o700))
        .map_err(|_| ReasonCode::Io)?;
    staged_file.sync_all().map_err(|_| ReasonCode::Io)?;

    // Confirm staging path still points to the EXACT original verified inode before exec!
    let check_path_matches = || -> Result<(), ReasonCode> {
        let fd = rfs::openat(
            staging.dir_fd(),
            &staged_name,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
            RMode::empty(),
        )
        .map_err(|_| ReasonCode::Digest)?;
        let f = File::from(fd);
        check_private_file(&f, 0o700).map_err(|_| ReasonCode::Digest)?;
        let meta = f.metadata().map_err(|_| ReasonCode::Io)?;
        if meta.dev() != image.dev || meta.ino() != image.ino || meta.len() != image.size {
            return Err(ReasonCode::Digest);
        }
        Ok(())
    };
    check_path_matches().inspect_err(|_| {
        staging.discard(&signed.manifest.sha256);
    })?;

    let staged_path = staging.path().join(&staged_name);
    run_self_test(
        &staged_path,
        signed.manifest.version,
        signed.manifest.target,
        self_test_timeout,
        cancel,
    )
    .inspect_err(|_| {
        staging.discard(&signed.manifest.sha256);
    })?;

    // Reconfirm staged path still resolves to the exact original verified inode after self-test!
    check_path_matches().inspect_err(|_| {
        staging.discard(&signed.manifest.sha256);
    })?;

    if cancel.load(Ordering::Acquire) {
        staging.discard(&signed.manifest.sha256);
        return Err(ReasonCode::Gone);
    }

    verify_live_unchanged(ident)?;
    let install_dir_fd =
        open_dir_nofollow_checked(&ident.install_dir, false, false).map_err(|_| ReasonCode::Io)?;
    let backup = prepare_backup_tmp(
        &install_dir_fd,
        &ident.exe_name,
        backup_tmp_name,
        &ident.image,
        current_version,
        false,
    )?;

    Ok(PreparedCandidate {
        signed,
        staged_name,
        _staged_file: staged_file,
        staged_dev: image.dev,
        staged_ino: image.ino,
        backup_tmp_name: backup.tmp_name,
        _backup_tmp_file: backup.file,
        backup_tmp_dev: backup.dev,
        backup_tmp_ino: backup.ino,
        backup_meta: backup.meta,
        job_id,
    })
}

/// Short, network-free atomic commit sequence driven through the shared
/// production [`run_commit_swap`] state machine.
pub fn commit_swap(
    ident: &InstallIdentity,
    config_dir_fd: &File,
    state: &mut UpdateStateFile,
    prepared: &PreparedCandidate,
    current_version: Version,
    probation_secs: i64,
) -> CommitOutcome {
    let mut ops = match RealOps::open(&ident.install_dir, &ident.exe_name, config_dir_fd, true) {
        Ok(o) => o,
        Err(code) => return CommitOutcome::PreRenameFailed(code),
    };
    let staged_sha = hex::encode(prepared.signed.manifest.sha256);
    run_commit_swap(
        &mut ops,
        state,
        &ident.image,
        &prepared.staged_name,
        prepared.staged_dev,
        prepared.staged_ino,
        prepared.signed.manifest.size,
        &staged_sha,
        &prepared.backup_tmp_name,
        prepared.backup_tmp_dev,
        prepared.backup_tmp_ino,
        &prepared.backup_meta,
        current_version,
        prepared.signed.manifest.version,
        probation_secs,
    )
}

/// Verified backup restoration driven through the shared production
/// [`run_restore_backup`] state machine. Always requires exact `expected_live_sha`.
pub fn restore_verified_backup(
    install_dir: &Path,
    exe_name: &str,
    config_dir_fd: &File,
    state: &mut UpdateStateFile,
    expected_live_sha: &str,
    abandoned_version: Version,
    reason: ReasonCode,
) -> Result<(), ReasonCode> {
    let mut ops = RealOps::open(install_dir, exe_name, config_dir_fd, false)?;
    run_restore_backup(
        &mut ops,
        state,
        expected_live_sha,
        abandoned_version,
        reason,
    )
}

/// Replace the current process image with `install_path` preserving argv[1..].
pub fn exec_installed(install_path: &Path, args: &[String]) -> io::Error {
    Command::new(install_path).args(args).exec()
}

/// Serializes probation confirmation vs deadline timeout vs authenticated
/// removal:
/// - Watchdog stays ALIVE during provisional `Confirming` so a failed journal
///   save NEVER disarms the watchdog (R2-1).
/// - `handoff_lock` serializes watchdog restore+exec with `on_removed` so
///   process replacement can NEVER outrace `gateway.json` deletion (R2-11).
pub struct ProbationGate {
    state: Arc<(Mutex<ProbationGateState>, Condvar)>,
    handoff_lock: Arc<Mutex<()>>,
    watchdog_handle: Mutex<Option<std::thread::JoinHandle<()>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GateStatus {
    Armed,
    Confirming,
    Removing,
    Final(ProbationWinner),
}

struct ProbationGateState {
    deadline: Instant,
    status: GateStatus,
    removal_requested: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbationWinner {
    Confirmed,
    TimedOut,
    Removed,
}

/// Final handoff token passed to the probation watchdog callback so credential
/// removal and final process replacement (`exec`) share a single serialized
/// owner (R3-1).
pub struct WatchdogHandoff {
    state: Arc<(Mutex<ProbationGateState>, Condvar)>,
    handoff_lock: Arc<Mutex<()>>,
}

impl WatchdogHandoff {
    /// Acquire the final handoff lock, re-check whether authenticated removal
    /// arrived at any time (including during successful OR failed restore),
    /// durably delete + sync credentials if so (propagating errors), and invoke
    /// `do_terminal(cred_res)` while STILL holding the handoff lock so neither
    /// `exec` nor `process::exit(1)` can cut off an in-flight credential
    /// removal (R3-1, R4-1).
    pub fn finalize_before_terminal<D, T>(&self, delete_cred: D, do_terminal: T) -> io::Result<()>
    where
        D: FnOnce() -> io::Result<()>,
        T: FnOnce(io::Result<()>),
    {
        let _handoff = self.handoff_lock.lock().unwrap();
        let removal_pending = self.state.0.lock().unwrap().removal_requested;
        let cred_res = if removal_pending {
            delete_cred()
        } else {
            Ok(())
        };
        match cred_res {
            Ok(()) => {
                do_terminal(Ok(()));
                Ok(())
            }
            Err(err) => {
                let copy = io::Error::new(err.kind(), err.to_string());
                do_terminal(Err(copy));
                Err(err)
            }
        }
    }
}

/// Result of requesting authenticated removal on a `ProbationGate`.
pub enum RemovalClaim {
    /// Removal won before timeout/confirm; caller owns the handoff lock and
    /// must delete `gateway.json` + restore `.prev` + exec.
    Won(Arc<Mutex<()>>),
    /// Watchdog already claimed timeout; caller acquires the shared handoff lock
    /// to order `gateway.json` deletion + sync BEFORE watchdog's `finalize_before_exec`,
    /// then drops the lock and joins watchdog (R3-1).
    WatchdogWon(Arc<Mutex<()>>),
    /// Probation was already durably confirmed before removal arrived.
    AlreadyConfirmed,
}

impl ProbationGate {
    /// Start the probation watchdog thread with an absolute monotonic deadline
    /// captured BEFORE thread creation. `on_timeout(handoff)` runs ONLY if the
    /// watchdog wins the mutex before confirm or removal, and MUST call
    /// `handoff.finalize_before_exec(...)` before replacing the process (R3-1).
    pub fn start<F>(remaining: Duration, on_timeout: F) -> io::Result<Self>
    where
        F: FnOnce(WatchdogHandoff) + Send + 'static,
    {
        let deadline = Instant::now() + remaining;
        let state = Arc::new((
            Mutex::new(ProbationGateState {
                deadline,
                status: GateStatus::Armed,
                removal_requested: false,
            }),
            Condvar::new(),
        ));
        let handoff_lock = Arc::new(Mutex::new(()));
        let bg_state = Arc::clone(&state);
        let bg_handoff = Arc::clone(&handoff_lock);
        let handle = std::thread::Builder::new()
            .name("probation-watchdog".into())
            .spawn(move || {
                let (lock, cvar) = &*bg_state;
                let mut guard = lock.lock().unwrap();
                loop {
                    match guard.status {
                        GateStatus::Final(_) => return,
                        GateStatus::Confirming | GateStatus::Removing => {
                            // Keep watchdog thread ALIVE while provisional confirm
                            // or removal I/O runs!
                            guard = cvar.wait(guard).unwrap();
                            continue;
                        }
                        GateStatus::Armed => {
                            let Some(left) = guard.deadline.checked_duration_since(Instant::now())
                            else {
                                guard.status = GateStatus::Final(ProbationWinner::TimedOut);
                                cvar.notify_all();
                                drop(guard);
                                let handoff = WatchdogHandoff {
                                    state: Arc::clone(&bg_state),
                                    handoff_lock: Arc::clone(&bg_handoff),
                                };
                                on_timeout(handoff);
                                return;
                            };
                            let (g, _) = cvar.wait_timeout(guard, left).unwrap();
                            guard = g;
                        }
                    }
                }
            })?;
        Ok(Self {
            state,
            handoff_lock,
            watchdog_handle: Mutex::new(Some(handle)),
        })
    }

    /// Begin a provisional confirmation claim BEFORE persisting the journal.
    /// Watchdog stays ALIVE until `finish_confirm()` or `abort_confirm()` (R2-1).
    pub fn begin_confirm(&self) -> bool {
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap();
        if guard.status != GateStatus::Armed || Instant::now() >= guard.deadline {
            return false;
        }
        guard.status = GateStatus::Confirming;
        cvar.notify_all();
        true
    }

    /// Publish final `Confirmed` winner AFTER durable journal persistence succeeds.
    pub fn finish_confirm(&self) {
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap();
        if guard.status == GateStatus::Confirming {
            guard.status = GateStatus::Final(ProbationWinner::Confirmed);
            cvar.notify_all();
        }
    }

    /// Revert a failed provisional confirmation back to `Armed` so the still-alive
    /// watchdog immediately resumes the exact original deadline (R2-1)!
    pub fn abort_confirm(&self) {
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap();
        if guard.status == GateStatus::Confirming {
            guard.status = GateStatus::Armed;
            cvar.notify_all();
        }
    }

    /// Claim authenticated removal, serialized with watchdog timeout & exec (R2-11).
    pub fn request_removal(&self) -> RemovalClaim {
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap();
        guard.removal_requested = true;
        match guard.status {
            GateStatus::Armed | GateStatus::Confirming => {
                guard.status = GateStatus::Removing;
                cvar.notify_all();
                RemovalClaim::Won(Arc::clone(&self.handoff_lock))
            }
            GateStatus::Removing => RemovalClaim::Won(Arc::clone(&self.handoff_lock)),
            GateStatus::Final(ProbationWinner::TimedOut) => {
                RemovalClaim::WatchdogWon(Arc::clone(&self.handoff_lock))
            }
            GateStatus::Final(ProbationWinner::Confirmed) => RemovalClaim::AlreadyConfirmed,
            GateStatus::Final(ProbationWinner::Removed) => {
                RemovalClaim::Won(Arc::clone(&self.handoff_lock))
            }
        }
    }

    pub fn finish_removal(&self) {
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap();
        if guard.status == GateStatus::Removing {
            guard.status = GateStatus::Final(ProbationWinner::Removed);
            cvar.notify_all();
        }
    }

    /// Wait for the watchdog thread to exit (used when `WatchdogWon` so the
    /// main thread never prematurely exits or re-enrolls while watchdog runs).
    pub fn join_watchdog(&self) {
        if let Some(handle) = self.watchdog_handle.lock().unwrap().take() {
            let _ = handle.join();
        }
    }

    #[cfg(test)]
    pub fn winner(&self) -> Option<ProbationWinner> {
        match self.state.0.lock().unwrap().status {
            GateStatus::Final(w) => Some(w),
            _ => None,
        }
    }
}

/// Compute remaining probation wait duration across wall-clock boots.
/// Returns `Duration::ZERO` (fail-safe rollback) if `now_unix >= deadline_unix`
/// OR if a backward wall-clock jump occurred (`now_unix < started_at_unix`).
pub fn remaining_probation(
    now_unix: i64,
    started_at_unix: i64,
    deadline_unix: i64,
    max_probation_secs: i64,
) -> Duration {
    if now_unix >= deadline_unix || now_unix < started_at_unix {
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
    use crate::update::state::{
        AtomicWriteFault, BackupTempRecord, BootOutcome, MAX_PROBATION_STARTS, PendingMeta,
        PendingPhase, STATE_FILE_NAME, StateLoad, load_state, run_boot_recovery,
        run_confirm_probation, save_state_with_fault,
    };
    use penatia_wire::release::UpdateState;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::AtomicUsize;
    use tempfile::TempDir;

    fn canonical_temp() -> (TempDir, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        (tmp, root)
    }

    struct FaultRealOps<'a> {
        inner: RealOps<'a>,
        now: i64,
        op_count: usize,
        fail_at_op: Option<usize>,
        journal_save_count: usize,
        journal_fault: Option<(usize, AtomicWriteFault, bool)>,
        fault_hits: usize,
    }

    impl<'a> FaultRealOps<'a> {
        fn wrap(inner: RealOps<'a>, now: i64, fail_at_op: Option<usize>) -> Self {
            Self {
                inner,
                now,
                op_count: 0,
                fail_at_op,
                journal_save_count: 0,
                journal_fault: None,
                fault_hits: 0,
            }
        }
        fn wrap_with_journal_fault(
            inner: RealOps<'a>,
            now: i64,
            save_index: usize,
            fault: AtomicWriteFault,
            preserve_tmp: bool,
        ) -> Self {
            Self {
                inner,
                now,
                op_count: 0,
                fail_at_op: None,
                journal_save_count: 0,
                journal_fault: Some((save_index, fault, preserve_tmp)),
                fault_hits: 0,
            }
        }
        fn step(&mut self) -> Result<(), ReasonCode> {
            self.op_count += 1;
            if self.fail_at_op == Some(self.op_count) {
                self.fault_hits += 1;
                return Err(ReasonCode::Io);
            }
            Ok(())
        }
    }

    impl UpdateOps for FaultRealOps<'_> {
        fn now_unix(&self) -> i64 {
            self.now
        }
        fn read_live_image(&self) -> Result<ImageIdentity, ReasonCode> {
            self.inner.read_live_image()
        }
        fn check_live_matches(&self, expected: &ImageIdentity) -> Result<(), ReasonCode> {
            self.inner.check_live_matches(expected)
        }
        fn read_prev_image(&self) -> Result<Option<ImageIdentity>, ReasonCode> {
            self.inner.read_prev_image()
        }
        fn check_staged_matches(
            &self,
            s: &str,
            d: u64,
            i: u64,
            sz: u32,
            sha: &str,
        ) -> Result<(), ReasonCode> {
            self.inner.check_staged_matches(s, d, i, sz, sha)
        }
        fn check_backup_tmp_matches(
            &self,
            t: &str,
            d: u64,
            i: u64,
            m: &BackupMeta,
        ) -> Result<(), ReasonCode> {
            self.inner.check_backup_tmp_matches(t, d, i, m)
        }
        fn save_journal(&mut self, state: &UpdateStateFile) -> Result<(), ReasonCode> {
            self.journal_save_count += 1;
            if let Some((target_idx, fault, preserve_tmp)) = self.journal_fault
                && self.journal_save_count == target_idx
            {
                return save_state_with_fault(
                    self.inner.config_dir_fd,
                    state,
                    fault,
                    preserve_tmp,
                    &mut self.fault_hits,
                )
                .map_err(|_| ReasonCode::Io);
            }
            self.step()?;
            self.inner.save_journal(state)
        }
        fn rename_backup_tmp_to_prev(&mut self, tmp: &str) -> Result<(), ReasonCode> {
            self.step()?;
            self.inner.rename_backup_tmp_to_prev(tmp)
        }
        fn rename_staged_to_live(&mut self, staged: &str) -> Result<(), ReasonCode> {
            self.step()?;
            self.inner.rename_staged_to_live(staged)
        }
        fn ensure_prev_executable(&mut self) -> Result<(), ReasonCode> {
            self.step()?;
            self.inner.ensure_prev_executable()
        }
        fn rename_prev_to_live(&mut self) -> Result<(), ReasonCode> {
            self.step()?;
            self.inner.rename_prev_to_live()
        }
        fn unlink_prev(&mut self) -> Result<(), ReasonCode> {
            self.step()?;
            self.inner.unlink_prev()
        }
        fn sync_install_dir(&mut self) -> Result<(), ReasonCode> {
            self.step()?;
            self.inner.sync_install_dir()
        }
        fn sync_staging_dir(&mut self) -> Result<(), ReasonCode> {
            self.step()?;
            self.inner.sync_staging_dir()
        }
    }

    #[test]
    fn failed_provisional_confirm_keeps_watchdog_alive_and_fires_at_deadline() {
        // Exact R2-1 reproduction: claim provisional confirm, let watchdog observe
        // `Confirming`, abort on simulated I/O error, and verify watchdog STILL
        // fires on the original deadline!
        let fired = Arc::new(AtomicUsize::new(0));
        let f2 = Arc::clone(&fired);
        let gate = ProbationGate::start(Duration::from_millis(120), move |_| {
            f2.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();

        assert!(gate.begin_confirm());
        // Sleep long enough for watchdog thread to wake and see `Confirming`.
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(fired.load(Ordering::SeqCst), 0);
        // Simulate journal save failure -> abort provisional confirm!
        gate.abort_confirm();
        // Watchdog MUST remain alive and fire at the original ~120 ms deadline!
        std::thread::sleep(Duration::from_millis(180));
        assert_eq!(
            fired.load(Ordering::SeqCst),
            1,
            "watchdog must remain alive and fire after aborted confirm"
        );
        assert_eq!(gate.winner(), Some(ProbationWinner::TimedOut));
        assert!(!gate.begin_confirm());
    }

    #[test]
    fn removal_and_timeout_handoff_serialize_before_process_replacement() {
        // R3-1: test BOTH orderings with a real credential file on disk and a
        // recording replacement callback asserting `gateway.json` is ALREADY
        // durably deleted at the exact moment replacement runs, AND test that
        // a credential deletion/sync error refuses replacement!

        // Ordering A: removal arrives BEFORE watchdog enters finalize_before_exec
        // (while restore is already running behind a barrier!).
        {
            let (_tmp, root) = canonical_temp();
            let cred_path = root.join("gateway.json");
            std::fs::write(&cred_path, b"{\"id\":\"revoked\"}").unwrap();
            let cred_wd = cred_path.clone();

            let restore_started = Arc::new(std::sync::Barrier::new(2));
            let restore_release = Arc::new(std::sync::Barrier::new(2));
            let b_start = Arc::clone(&restore_started);
            let b_rel = Arc::clone(&restore_release);
            let cred_absent_at_exec = Arc::new(AtomicBool::new(false));
            let exec_flag = Arc::clone(&cred_absent_at_exec);
            let exec_called = Arc::new(AtomicBool::new(false));
            let exec_called_bg = Arc::clone(&exec_called);

            let gate = ProbationGate::start(Duration::from_millis(30), move |handoff| {
                // Signal that timeout fired and restore is in progress!
                b_start.wait();
                // Wait while removal arrives mid-restore!
                b_rel.wait();
                let res = handoff.finalize_before_terminal(
                    || {
                        match std::fs::remove_file(&cred_wd) {
                            Ok(()) => {}
                            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                            Err(e) => return Err(e),
                        }
                        File::open(cred_wd.parent().unwrap())?.sync_all()?;
                        Ok(())
                    },
                    |cred_res| {
                        assert!(cred_res.is_ok());
                        exec_called_bg.store(true, Ordering::SeqCst);
                        exec_flag.store(!cred_wd.exists(), Ordering::SeqCst);
                    },
                );
                assert!(res.is_ok());
            })
            .unwrap();

            restore_started.wait();
            assert_eq!(gate.winner(), Some(ProbationWinner::TimedOut));
            // Removal arrives WHILE watchdog is inside restore!
            let RemovalClaim::WatchdogWon(lock) = gate.request_removal() else {
                panic!("expected WatchdogWon");
            };
            // Release watchdog so it races against main thread on handoff_lock!
            restore_release.wait();
            {
                let _g = lock.lock().unwrap();
                let _ = std::fs::remove_file(&cred_path);
                File::open(&root).unwrap().sync_all().unwrap();
            }
            gate.join_watchdog();
            assert!(exec_called.load(Ordering::SeqCst));
            assert!(
                cred_absent_at_exec.load(Ordering::SeqCst),
                "gateway.json MUST be durably deleted BEFORE watchdog exec when removal arrives during restore"
            );
            assert!(!cred_path.exists());
        }

        // Ordering B: removal arrives BEFORE watchdog enters restore (held on handoff_lock).
        {
            let (_tmp, root) = canonical_temp();
            let cred_path = root.join("gateway.json");
            std::fs::write(&cred_path, b"{\"id\":\"revoked\"}").unwrap();
            let cred_wd = cred_path.clone();

            let cred_absent_at_exec = Arc::new(AtomicBool::new(false));
            let exec_flag = Arc::clone(&cred_absent_at_exec);
            let gate = ProbationGate::start(Duration::from_millis(30), move |handoff| {
                handoff
                    .finalize_before_terminal(
                        || {
                            match std::fs::remove_file(&cred_wd) {
                                Ok(()) => {}
                                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                                Err(e) => return Err(e),
                            }
                            File::open(cred_wd.parent().unwrap())?.sync_all()?;
                            Ok(())
                        },
                        |cred_res| {
                            assert!(cred_res.is_ok());
                            exec_flag.store(!cred_wd.exists(), Ordering::SeqCst);
                        },
                    )
                    .unwrap();
            })
            .unwrap();

            let held = gate.handoff_lock.lock().unwrap();
            std::thread::sleep(Duration::from_millis(70));
            assert_eq!(gate.winner(), Some(ProbationWinner::TimedOut));
            assert!(matches!(
                gate.request_removal(),
                RemovalClaim::WatchdogWon(_)
            ));
            drop(held);
            gate.join_watchdog();
            assert!(
                cred_absent_at_exec.load(Ordering::SeqCst),
                "watchdog must delete credential before exec when removal arrived before handoff"
            );
            assert!(!cred_path.exists());
        }

        // Ordering C: credential deletion/sync failure MUST propagate Err and refuse exec!
        {
            let exec_called = Arc::new(AtomicBool::new(false));
            let exec_called_bg = Arc::clone(&exec_called);
            let saw_err = Arc::new(AtomicBool::new(false));
            let saw_err_bg = Arc::clone(&saw_err);

            let gate = ProbationGate::start(Duration::from_millis(30), move |handoff| {
                let res = handoff.finalize_before_terminal(
                    || Err(io::Error::other("simulated sync failure")),
                    |cred_res| {
                        if cred_res.is_ok() {
                            exec_called_bg.store(true, Ordering::SeqCst);
                        }
                    },
                );
                if res.is_err() {
                    saw_err_bg.store(true, Ordering::SeqCst);
                }
            })
            .unwrap();

            let held = gate.handoff_lock.lock().unwrap();
            std::thread::sleep(Duration::from_millis(70));
            assert!(matches!(
                gate.request_removal(),
                RemovalClaim::WatchdogWon(_)
            ));
            drop(held);
            gate.join_watchdog();
            assert!(saw_err.load(Ordering::SeqCst));
            assert!(
                !exec_called.load(Ordering::SeqCst),
                "exec MUST NOT run if credential deletion/sync failed"
            );
        }
    }

    #[test]
    fn bare_argv0_path_symlink_and_same_size_replacements_are_rejected() {
        let (_tmp, root) = canonical_temp();
        let real_dir = root.join("real");
        let path_dir = root.join("pathbin");
        std::fs::create_dir_all(&real_dir).unwrap();
        std::fs::create_dir_all(&path_dir).unwrap();
        std::fs::set_permissions(&real_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&path_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let real_bin = real_dir.join("penatia-agent");
        std::fs::write(&real_bin, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&real_bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        let sym_bin = path_dir.join("penatia-agent");
        symlink(&real_bin, &sym_bin).unwrap();

        // R2-5: bare `penatia-agent` resolved through PATH containing symlink MUST be rejected!
        let path_with_sym = format!("{}:{}", path_dir.display(), real_dir.display());
        assert!(invoked_via_symlink_with_path(
            Some(Path::new("penatia-agent")),
            Some(OsStr::new(&path_with_sym))
        ));
        // Real non-symlink dir first in PATH is accepted!
        let path_with_real = format!("{}:{}", real_dir.display(), path_dir.display());
        assert!(!invoked_via_symlink_with_path(
            Some(Path::new("penatia-agent")),
            Some(OsStr::new(&path_with_real))
        ));
        // Unresolvable bare name fails closed!
        assert!(invoked_via_symlink_with_path(
            Some(Path::new("nonexistent-agent")),
            Some(OsStr::new(&path_with_real))
        ));

        // R2-4: same-size replacement at staged path and temp backup path MUST be rejected!
        let cfg_dir = root.join("cfg");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::set_permissions(&cfg_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let cfg_fd = open_dir_nofollow_checked(&cfg_dir, false, true).unwrap();
        let staging = StagingDir::open_in(&real_dir).unwrap();
        let sname = "stage-0000000000000000000000000000000000000000000000000000000000000002.part";
        let spath = staging.path().join(sname);
        std::fs::write(&spath, b"AAAAAAAA").unwrap();
        std::fs::set_permissions(&spath, std::fs::Permissions::from_mode(0o700)).unwrap();
        let orig_fd = File::open(&spath).unwrap();
        let orig_meta = orig_fd.metadata().unwrap();

        // Replace with a DIFFERENT file of the EXACT SAME 8-byte size while orig_fd stays open!
        std::fs::remove_file(&spath).unwrap();
        std::fs::write(&spath, b"BBBBBBBB").unwrap();
        std::fs::set_permissions(&spath, std::fs::Permissions::from_mode(0o700)).unwrap();
        let ops = RealOps::open(&real_dir, "penatia-agent", &cfg_fd, true).unwrap();
        assert_eq!(
            ops.check_staged_matches(sname, orig_meta.dev(), orig_meta.ino(), 8, &"a".repeat(64)),
            Err(ReasonCode::Digest)
        );
        drop(orig_fd);

        // Same-size replacement of backup temp file MUST be rejected before `.prev` promotion!
        let bpath = real_dir.join("penatia-agent.prev.tmp-0123456789abcdef");
        std::fs::write(&bpath, b"11111111").unwrap();
        std::fs::set_permissions(&bpath, std::fs::Permissions::from_mode(0o700)).unwrap();
        let b_orig = File::open(&bpath).unwrap();
        let b_meta = b_orig.metadata().unwrap();
        std::fs::remove_file(&bpath).unwrap();
        std::fs::write(&bpath, b"22222222").unwrap();
        std::fs::set_permissions(&bpath, std::fs::Permissions::from_mode(0o700)).unwrap();
        let bmeta = BackupMeta {
            version: "0.2.0".into(),
            sha256: "a".repeat(64),
            size: 8,
        };
        assert_eq!(
            ops.check_backup_tmp_matches(
                "penatia-agent.prev.tmp-0123456789abcdef",
                b_meta.dev(),
                b_meta.ino(),
                &bmeta
            ),
            Err(ReasonCode::History)
        );
        drop(b_orig);
    }

    #[test]
    fn probation_expires_without_gateway_and_rejects_expired_confirm_and_clock_rollback() {
        assert_eq!(
            remaining_probation(1000, 1000, 1600, 600),
            Duration::from_secs(600)
        );
        assert_eq!(
            remaining_probation(1300, 1000, 1600, 600),
            Duration::from_secs(300)
        );
        assert_eq!(remaining_probation(999, 1000, 1600, 600), Duration::ZERO);
        assert_eq!(remaining_probation(500, 1000, 1600, 600), Duration::ZERO);
        assert_eq!(remaining_probation(1600, 1000, 1600, 600), Duration::ZERO);

        let fired = Arc::new(AtomicUsize::new(0));
        let f2 = Arc::clone(&fired);
        let gate = ProbationGate::start(Duration::from_millis(30), move |_| {
            f2.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(fired.load(Ordering::SeqCst), 1);
        assert_eq!(gate.winner(), Some(ProbationWinner::TimedOut));
        assert!(!gate.begin_confirm());

        // Deterministic delayed-watchdog test: expired deadline rejects begin_confirm!
        let expired_gate = ProbationGate {
            state: Arc::new((
                Mutex::new(ProbationGateState {
                    deadline: Instant::now() - Duration::from_secs(1),
                    status: GateStatus::Armed,
                    removal_requested: false,
                }),
                Condvar::new(),
            )),
            handoff_lock: Arc::new(Mutex::new(())),
            watchdog_handle: Mutex::new(None),
        };
        assert!(!expired_gate.begin_confirm());
    }

    #[test]
    fn only_one_of_confirm_and_timeout_wins() {
        for _ in 0..20 {
            let fired = Arc::new(AtomicUsize::new(0));
            let f2 = Arc::clone(&fired);
            let gate = ProbationGate::start(Duration::from_millis(10), move |_| {
                f2.fetch_add(1, Ordering::SeqCst);
            })
            .unwrap();
            let confirmed = gate.begin_confirm();
            if confirmed {
                gate.finish_confirm();
            }
            std::thread::sleep(Duration::from_millis(40));
            let timed_out = fired.load(Ordering::SeqCst);
            assert_eq!(usize::from(confirmed) + timed_out, 1);
        }
    }

    #[test]
    fn real_directory_fault_injection_replays_every_commit_and_recovery_boundary() {
        let old_bytes = b"#!/bin/sh\necho penatia-agent 0.2.0\n".to_vec();
        let new_bytes = b"#!/bin/sh\necho penatia-agent 0.2.1\n".to_vec();
        let staged_name =
            "stage-0000000000000000000000000000000000000000000000000000000000000001.part";

        let setup_dir = |force_copy: bool| {
            let (_tmp, root) = canonical_temp();
            let bin_dir = root.join("bin");
            let cfg_dir = root.join("cfg");
            std::fs::create_dir_all(&bin_dir).unwrap();
            std::fs::create_dir_all(&cfg_dir).unwrap();
            std::fs::set_permissions(&bin_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::set_permissions(&cfg_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

            let live_path = bin_dir.join("penatia-agent");
            std::fs::write(&live_path, &old_bytes).unwrap();
            std::fs::set_permissions(&live_path, std::fs::Permissions::from_mode(0o700)).unwrap();
            let gw_path = cfg_dir.join("gateway.json");
            let conol_path = cfg_dir.join("conol.json");
            std::fs::write(&gw_path, b"{\"id\":\"keep\"}").unwrap();
            std::fs::write(&conol_path, b"{\"keep\":true}").unwrap();
            // Place an unrelated file matching the temp-backup pattern so EVERY
            // recovery path proves it NEVER touches untracked files (R4-2)!
            let unrelated_marker = bin_dir.join("penatia-agent.prev.tmp-0123456789abcdef");
            std::fs::write(&unrelated_marker, b"unrelated-keep").unwrap();

            let ident = inspect_install_readonly(&live_path, Some(&live_path)).unwrap();
            let staging = StagingDir::open_in(&bin_dir).unwrap();
            let staged_path = staging.path().join(staged_name);
            std::fs::write(&staged_path, &new_bytes).unwrap();
            std::fs::set_permissions(&staged_path, std::fs::Permissions::from_mode(0o700)).unwrap();
            let staged_meta = std::fs::metadata(&staged_path).unwrap();
            let new_sha = super::super::state::sha256_file(&staged_path).unwrap().0;

            let install_dir_fd = open_dir_nofollow_checked(&bin_dir, false, false).unwrap();
            let cfg_dir_fd = open_dir_nofollow_checked(&cfg_dir, false, true).unwrap();
            let tmp_name = generate_backup_tmp_name();
            let mut st = UpdateStateFile::empty(
                live_path.to_string_lossy().into_owned(),
                Some(ident.image.sha256.clone()),
            );
            st.charge_attempt(Version(0, 2, 1), Version(0, 2, 0), 1000)
                .unwrap();
            st.backup_tmp = Some(BackupTempRecord {
                name: tmp_name.clone(),
                version: "0.2.0".into(),
                sha256: ident.image.sha256.clone(),
                size: old_bytes.len() as u32,
                dev: None,
                ino: None,
            });
            save_state(&cfg_dir_fd, &st).unwrap();
            let backup = prepare_backup_tmp(
                &install_dir_fd,
                "penatia-agent",
                &tmp_name,
                &ident.image,
                Version(0, 2, 0),
                force_copy,
            )
            .unwrap();
            if force_copy {
                assert_ne!(
                    backup.ino, ident.image.ino,
                    "real copy backup MUST have distinct inode from live"
                );
            } else {
                assert_eq!(
                    backup.ino, ident.image.ino,
                    "real link backup MUST share inode with live"
                );
            }
            if let Some(ref mut bt) = st.backup_tmp {
                bt.dev = Some(backup.dev);
                bt.ino = Some(backup.ino);
            }
            save_state(&cfg_dir_fd, &st).unwrap();

            (
                _tmp,
                bin_dir,
                cfg_dir,
                live_path,
                gw_path,
                conol_path,
                unrelated_marker,
                ident,
                staged_meta,
                new_sha,
                install_dir_fd,
                cfg_dir_fd,
                backup,
                st,
            )
        };

        for force_copy in [false, true] {
            // 1. Preparation crash boundaries (R4-2, R4-3): crash after creating
            //    `backup_tmp` BEFORE rename to `.prev` (both with and without
            //    persisted `(dev, ino)`). Reconciliation MUST clean `backup_tmp`,
            //    preserve `unrelated_marker`, and restore `nlink == 1`!
            for record_dev_ino in [false, true] {
                let (
                    _tmp,
                    bin_dir,
                    _cfg_dir,
                    live_path,
                    _gw,
                    _conol,
                    unrelated_marker,
                    _ident,
                    _sm,
                    _new_sha,
                    _idir,
                    cfg_dir_fd,
                    backup,
                    mut st,
                ) = setup_dir(force_copy);
                if !record_dev_ino {
                    if let Some(ref mut bt) = st.backup_tmp {
                        bt.dev = None;
                        bt.ino = None;
                    }
                    save_state(&cfg_dir_fd, &st).unwrap();
                }
                let tmp_path = bin_dir.join(&backup.tmp_name);
                assert!(tmp_path.exists());
                reconcile_interrupted_backup_before_eligibility(
                    &bin_dir,
                    "penatia-agent",
                    &cfg_dir_fd,
                    &mut st,
                    Version(0, 2, 0),
                )
                .unwrap();
                assert!(!tmp_path.exists(), "recorded backup_tmp must be cleaned");
                assert!(st.backup_tmp.is_none());
                assert_eq!(std::fs::read(&unrelated_marker).unwrap(), b"unrelated-keep");
                assert!(inspect_install_readonly(&live_path, Some(&live_path)).is_ok());
            }

            // 2. TRUE sudden-crash snapshot right AFTER `rename_backup_tmp_to_prev`
            //    + `sync_install_dir` and BEFORE `save_journal(install_intent)`
            //    (NO error compensation!). Verify distinct inode in copy mode and
            //    first-boot reconciliation restores single-link eligibility!
            {
                let (
                    _tmp,
                    bin_dir,
                    _cfg_dir,
                    live_path,
                    _gw,
                    _conol,
                    unrelated_marker,
                    ident,
                    _sm,
                    _new_sha,
                    _idir,
                    cfg_dir_fd,
                    backup,
                    mut st,
                ) = setup_dir(force_copy);
                let mut ops = RealOps::open(&bin_dir, "penatia-agent", &cfg_dir_fd, true).unwrap();
                ops.rename_backup_tmp_to_prev(&backup.tmp_name).unwrap();
                ops.sync_install_dir().unwrap();
                let prev_meta = std::fs::metadata(bin_dir.join(PREV_FILE_NAME)).unwrap();
                if force_copy {
                    assert_ne!(prev_meta.ino(), ident.image.ino);
                } else {
                    assert_eq!(prev_meta.ino(), ident.image.ino);
                }
                reconcile_interrupted_backup_before_eligibility(
                    &bin_dir,
                    "penatia-agent",
                    &cfg_dir_fd,
                    &mut st,
                    Version(0, 2, 0),
                )
                .unwrap();
                assert!(!bin_dir.join(PREV_FILE_NAME).exists());
                assert!(st.backup_tmp.is_none());
                assert_eq!(std::fs::read(&unrelated_marker).unwrap(), b"unrelated-keep");
                assert!(inspect_install_readonly(&live_path, Some(&live_path)).is_ok());
            }

            // 3. TRUE sudden-crash snapshot right AFTER durable `save_journal(install_intent)`
            //    and BEFORE `rename_staged_to_live` (NO error compensation!) -> replay
            //    a SECOND crash during boot recovery cleanup at EVERY op boundary
            //    (1: unlink_prev, 2: sync_install_dir, 3: save_journal), asserting
            //    `fault_hits == 1` on EVERY SINGLE ONE! (R4-3)
            let mut cleanup_fault_hits = 0usize;
            for cleanup_fail_op in 1..=3usize {
                let (
                    _tmp,
                    bin_dir,
                    _cfg_dir,
                    live_path,
                    gw_path,
                    conol_path,
                    unrelated_marker,
                    ident,
                    _sm,
                    new_sha,
                    _idir,
                    cfg_dir_fd,
                    backup,
                    mut st,
                ) = setup_dir(force_copy);
                let mut ops = RealOps::open(&bin_dir, "penatia-agent", &cfg_dir_fd, true).unwrap();
                ops.rename_backup_tmp_to_prev(&backup.tmp_name).unwrap();
                ops.sync_install_dir().unwrap();
                st.backup_tmp = None;
                st.backup = Some(backup.meta.clone());
                st.pending = Some(PendingMeta {
                    phase: PendingPhase::Install,
                    from: "0.2.0".into(),
                    to: "0.2.1".into(),
                    sha256: new_sha,
                    abandoned_sha256: None,
                    started_at: 1000,
                    deadline: 1600,
                    starts: 0,
                    reason: None,
                });
                ops.save_journal(&st).unwrap();
                // Sudden SIGKILL / power loss BEFORE `rename_staged_to_live`!
                assert_eq!(std::fs::read(&live_path).unwrap(), old_bytes);
                let prev_meta = std::fs::metadata(bin_dir.join(PREV_FILE_NAME)).unwrap();
                if force_copy {
                    assert_ne!(
                        prev_meta.ino(),
                        ident.image.ino,
                        "copy snapshot MUST exercise distinct-inode recovery branch"
                    );
                } else {
                    assert_eq!(
                        prev_meta.ino(),
                        ident.image.ino,
                        "link snapshot MUST exercise same-inode recovery branch"
                    );
                }

                // Boot #1 crashes during recovery cleanup at `cleanup_fail_op`!
                let StateLoad::Loaded(mut loaded1) =
                    load_state(&cfg_dir_fd, &live_path.to_string_lossy())
                else {
                    panic!("journal unreadable");
                };
                let mut crash_cleanup = FaultRealOps::wrap(
                    RealOps::open(&bin_dir, "penatia-agent", &cfg_dir_fd, false).unwrap(),
                    1100,
                    Some(cleanup_fail_op),
                );
                let out1 = run_boot_recovery(&mut crash_cleanup, Version(0, 2, 0), &mut loaded1);
                assert_eq!(
                    crash_cleanup.fault_hits, 1,
                    "cleanup fault {cleanup_fail_op} MUST actually be hit (force_copy={force_copy})"
                );
                assert!(matches!(
                    out1,
                    BootOutcome::ManualRequired {
                        code: ReasonCode::Io,
                        ..
                    }
                ));
                cleanup_fault_hits += crash_cleanup.fault_hits;
                if cleanup_fail_op == 3 {
                    // `.prev` was already unlinked before save_journal failed!
                    assert!(!bin_dir.join(PREV_FILE_NAME).exists());
                }

                // Boot #2 reloads from disk and completes recovery cleanly!
                let StateLoad::Loaded(mut loaded2) =
                    load_state(&cfg_dir_fd, &live_path.to_string_lossy())
                else {
                    panic!("journal unreadable after cleanup crash");
                };
                let mut boot_ops = FaultRealOps::wrap(
                    RealOps::open(&bin_dir, "penatia-agent", &cfg_dir_fd, false).unwrap(),
                    1150,
                    None,
                );
                let out2 = run_boot_recovery(&mut boot_ops, Version(0, 2, 0), &mut loaded2);
                assert_eq!(
                    out2,
                    BootOutcome::Ready {
                        state: UpdateState::Failed,
                        subject: Some(Version(0, 2, 1)),
                        code: Some(ReasonCode::Swap),
                    }
                );
                assert!(loaded2.backup.is_none());
                assert!(loaded2.pending.is_none());
                assert!(!bin_dir.join(PREV_FILE_NAME).exists());
                assert!(inspect_install_readonly(&live_path, Some(&live_path)).is_ok());
                assert_eq!(std::fs::read(&unrelated_marker).unwrap(), b"unrelated-keep");
                assert_eq!(std::fs::read(&gw_path).unwrap(), b"{\"id\":\"keep\"}");
                assert_eq!(std::fs::read(&conol_path).unwrap(), b"{\"keep\":true}");
            }
            assert_eq!(cleanup_fault_hits, 3);

            // 4. Error-compensation sweep across ALL 7 operations inside `run_commit_swap`
            //    (1: invalidate old backup journal, 2: rename backup_tmp->.prev,
            //     3: sync_install_dir, 4: save install intent journal,
            //     5: rename staged->live, 6: sync_staging_dir, 7: sync_install_dir),
            //    asserting `fault_hits >= 1` for EVERY single boundary!
            for fail_at in 1..=7usize {
                let (
                    _tmp,
                    bin_dir,
                    _cfg_dir,
                    live_path,
                    gw_path,
                    conol_path,
                    unrelated_marker,
                    ident,
                    staged_meta,
                    new_sha,
                    _idir,
                    cfg_dir_fd,
                    backup,
                    mut st,
                ) = setup_dir(force_copy);

                let real = RealOps::open(&bin_dir, "penatia-agent", &cfg_dir_fd, true).unwrap();
                let mut fops = FaultRealOps::wrap(real, 1000, Some(fail_at));
                let commit_out = run_commit_swap(
                    &mut fops,
                    &mut st,
                    &ident.image,
                    staged_name,
                    staged_meta.dev(),
                    staged_meta.ino(),
                    new_bytes.len() as u32,
                    &new_sha,
                    &backup.tmp_name,
                    backup.dev,
                    backup.ino,
                    &backup.meta,
                    Version(0, 2, 0),
                    Version(0, 2, 1),
                    600,
                );
                assert_eq!(
                    fops.fault_hits, 1,
                    "commit fault fail_at={fail_at} MUST actually be hit (force_copy={force_copy})"
                );

                let live_on_disk = std::fs::read(&live_path).unwrap();
                assert!(live_on_disk == old_bytes || live_on_disk == new_bytes);
                let running_ver = if live_on_disk == old_bytes {
                    Version(0, 2, 0)
                } else {
                    Version(0, 2, 1)
                };
                if live_on_disk == new_bytes {
                    assert!(matches!(
                        commit_out,
                        CommitOutcome::SwappedExec | CommitOutcome::AmbiguousPostRename(_)
                    ));
                }

                let StateLoad::Loaded(mut loaded) =
                    load_state(&cfg_dir_fd, &live_path.to_string_lossy())
                else {
                    panic!("journal unreadable after fail_at={fail_at}");
                };
                reconcile_interrupted_backup_before_eligibility(
                    &bin_dir,
                    "penatia-agent",
                    &cfg_dir_fd,
                    &mut loaded,
                    running_ver,
                )
                .unwrap();

                let mut boot_ops = FaultRealOps::wrap(
                    RealOps::open(&bin_dir, "penatia-agent", &cfg_dir_fd, false).unwrap(),
                    1100,
                    None,
                );
                let boot_out = run_boot_recovery(&mut boot_ops, running_ver, &mut loaded);
                match boot_out {
                    BootOutcome::Ready { .. } => {
                        assert_eq!(live_on_disk, old_bytes);
                        assert!(loaded.backup.is_none());
                        assert!(loaded.backup_tmp.is_none());
                        assert!(!bin_dir.join(PREV_FILE_NAME).exists());
                        assert!(!bin_dir.join(&backup.tmp_name).exists());
                        assert!(inspect_install_readonly(&live_path, Some(&live_path)).is_ok());
                    }
                    BootOutcome::Probation {
                        starts: 1,
                        live_image,
                        ..
                    } => {
                        assert_eq!(live_on_disk, new_bytes);
                        // Fault during confirm save_journal (assert hit!) -> retry succeeds!
                        let mut fail_confirm = FaultRealOps::wrap(
                            RealOps::open(&bin_dir, "penatia-agent", &cfg_dir_fd, false).unwrap(),
                            1100,
                            Some(1),
                        );
                        assert!(
                            run_confirm_probation(
                                &mut fail_confirm,
                                &mut loaded,
                                &live_image,
                                Version(0, 2, 1),
                            )
                            .is_err()
                        );
                        assert_eq!(fail_confirm.fault_hits, 1);
                        assert!(loaded.pending.is_some());

                        run_confirm_probation(
                            &mut boot_ops,
                            &mut loaded,
                            &live_image,
                            Version(0, 2, 1),
                        )
                        .unwrap();
                        assert_eq!(
                            loaded.last.as_ref().unwrap().state,
                            UpdateState::Applied.as_str()
                        );
                    }
                    other => panic!("unexpected boot outcome {other:?} at fail_at={fail_at}"),
                }
                assert_eq!(std::fs::read(&unrelated_marker).unwrap(), b"unrelated-keep");
                assert_eq!(std::fs::read(&gw_path).unwrap(), b"{\"id\":\"keep\"}");
                assert_eq!(std::fs::read(&conol_path).unwrap(), b"{\"keep\":true}");
            }

            // 5. EVERY restore persistence boundary (1: ensure_prev_executable,
            //    2: save_journal Restore intent, 3: rename_prev_to_live,
            //    4: sync_install_dir, 5: save_journal finalize rolled-back) tested
            //    independently from a fresh start-cap-reached probation snapshot,
            //    asserting `fault_hits == 1` on ALL FIVE and clean next-boot recovery! (R4-3)
            for restore_fail_op in 1..=5usize {
                let (
                    _tmp,
                    bin_dir,
                    cfg_dir,
                    live_path,
                    gw_path,
                    conol_path,
                    unrelated_marker,
                    ident,
                    staged_meta,
                    new_sha,
                    _idir,
                    cfg_dir_fd,
                    backup,
                    mut st,
                ) = setup_dir(force_copy);
                // 0. Real-directory journal partial-write crash boundary using
                //    the ACTUAL `save_state_with_fault` atomic writer (§8.1, R5-2)!
                let mut partial_hits = 0usize;
                assert!(
                    save_state_with_fault(
                        &cfg_dir_fd,
                        &st,
                        AtomicWriteFault::PartialWrite,
                        true,
                        &mut partial_hits,
                    )
                    .is_err()
                );
                assert_eq!(partial_hits, 1);
                assert!(
                    std::fs::read_dir(&cfg_dir).unwrap().flatten().any(|e| {
                        let n = e.file_name().to_string_lossy().into_owned();
                        n.starts_with(".update-state.json-") && n.ends_with(".tmp")
                    }),
                    "real atomic writer must have left a truncated .update-state.json-<hex>.tmp"
                );
                let fresh_cfg = open_dir_nofollow_checked(&cfg_dir, false, true).unwrap();
                assert!(matches!(
                    load_state(&fresh_cfg, &live_path.to_string_lossy()),
                    StateLoad::Loaded(_)
                ));

                let mut ops = FaultRealOps::wrap(
                    RealOps::open(&bin_dir, "penatia-agent", &cfg_dir_fd, true).unwrap(),
                    1000,
                    None,
                );
                assert_eq!(
                    run_commit_swap(
                        &mut ops,
                        &mut st,
                        &ident.image,
                        staged_name,
                        staged_meta.dev(),
                        staged_meta.ino(),
                        new_bytes.len() as u32,
                        &new_sha,
                        &backup.tmp_name,
                        backup.dev,
                        backup.ino,
                        &backup.meta,
                        Version(0, 2, 0),
                        Version(0, 2, 1),
                        600,
                    ),
                    CommitOutcome::SwappedExec
                );
                let mut boot_ops = FaultRealOps::wrap(
                    RealOps::open(&bin_dir, "penatia-agent", &cfg_dir_fd, false).unwrap(),
                    1100,
                    None,
                );
                for s in 1..=MAX_PROBATION_STARTS {
                    let out = run_boot_recovery(&mut boot_ops, Version(0, 2, 1), &mut st);
                    assert!(matches!(out, BootOutcome::Probation { starts, .. } if starts == s));
                }

                // 4th boot hits `restore_fail_op` inside `run_restore_backup`!
                let mut crash_restore = FaultRealOps::wrap(
                    RealOps::open(&bin_dir, "penatia-agent", &cfg_dir_fd, false).unwrap(),
                    1100,
                    Some(restore_fail_op),
                );
                let StateLoad::Loaded(mut st_step) =
                    load_state(&cfg_dir_fd, &live_path.to_string_lossy())
                else {
                    panic!("journal unreadable before restore fault {restore_fail_op}");
                };
                let out_fail =
                    run_boot_recovery(&mut crash_restore, Version(0, 2, 1), &mut st_step);
                assert_eq!(
                    crash_restore.fault_hits, 1,
                    "restore fault op {restore_fail_op} MUST actually be hit (force_copy={force_copy})"
                );
                assert!(matches!(
                    out_fail,
                    BootOutcome::ManualRequired {
                        code: ReasonCode::Io,
                        ..
                    }
                ));

                // Next boot reloads from disk and finishes recovery cleanly!
                let StateLoad::Loaded(mut reloaded) =
                    load_state(&cfg_dir_fd, &live_path.to_string_lossy())
                else {
                    panic!("journal unreadable after restore fault {restore_fail_op}");
                };
                let cur_v = if std::fs::read(&live_path).unwrap() == old_bytes {
                    Version(0, 2, 0)
                } else {
                    Version(0, 2, 1)
                };
                let out_final = run_boot_recovery(&mut boot_ops, cur_v, &mut reloaded);
                assert!(matches!(
                    out_final,
                    BootOutcome::RestoredExec { .. }
                        | BootOutcome::Ready {
                            state: UpdateState::RolledBack,
                            ..
                        }
                ));
                assert_eq!(std::fs::read(&live_path).unwrap(), old_bytes);
                assert!(!bin_dir.join(PREV_FILE_NAME).exists());
                assert!(reloaded.pending.is_none());
                assert!(reloaded.backup.is_none());
                assert_eq!(std::fs::read(&unrelated_marker).unwrap(), b"unrelated-keep");
                assert_eq!(std::fs::read(&gw_path).unwrap(), b"{\"id\":\"keep\"}");
                assert_eq!(std::fs::read(&conol_path).unwrap(), b"{\"keep\":true}");
            }
        }
    }

    #[test]
    fn real_journal_atomic_write_boundaries_and_recovery_replay() {
        // R5-2: Exercise EVERY atomic-write boundary of the real shared journal
        // writer (`CreateTmp`, `PartialWrite`, `SyncTmp`, `Rename`, and
        // `SyncParentAfterRename` — covering BOTH permitted pre-dir-sync
        // outcomes: visible rename persisted vs rename lost before parent sync!)
        // for BOTH hard-link (`force_copy = false`) and distinct-inode copy
        // (`force_copy = true`), on BOTH install-intent AND restore-intent saves,
        // reloading from fresh directory handles and replaying a second
        // interruption during recovery!
        let old_bytes = b"#!/bin/sh\necho penatia-agent 0.2.0\n".to_vec();
        let new_bytes = b"#!/bin/sh\necho penatia-agent 0.2.1\n".to_vec();
        let staged_name =
            "stage-0000000000000000000000000000000000000000000000000000000000000001.part";
        let faults = [
            (AtomicWriteFault::CreateTmp, false),
            (AtomicWriteFault::PartialWrite, false),
            (AtomicWriteFault::PartialWrite, true),
            (AtomicWriteFault::SyncTmp, false),
            (AtomicWriteFault::SyncTmp, true),
            (AtomicWriteFault::Rename, false),
            (AtomicWriteFault::SyncParentAfterRename, false),
        ];

        for force_copy in [false, true] {
            for &(fault, preserve_tmp) in &faults {
                // Part A: Install-intent save boundary (NO error compensation:
                // sudden crash inside `write_atomic_private` right after
                // `rename_backup_tmp_to_prev` + `sync_install_dir`!).
                // For `SyncParentAfterRename`, test BOTH permitted pre-sync
                // outcomes (rename_survived = true AND rename_survived = false)!
                let outcomes: &[bool] = if fault == AtomicWriteFault::SyncParentAfterRename {
                    &[true, false]
                } else {
                    &[false]
                };
                for &rename_survived in outcomes {
                    let (_tmp, root) = canonical_temp();
                    let bin_dir = root.join("bin");
                    let cfg_dir = root.join("cfg");
                    std::fs::create_dir_all(&bin_dir).unwrap();
                    std::fs::create_dir_all(&cfg_dir).unwrap();
                    std::fs::set_permissions(&bin_dir, std::fs::Permissions::from_mode(0o700))
                        .unwrap();
                    std::fs::set_permissions(&cfg_dir, std::fs::Permissions::from_mode(0o700))
                        .unwrap();

                    let live_path = bin_dir.join("penatia-agent");
                    std::fs::write(&live_path, &old_bytes).unwrap();
                    std::fs::set_permissions(&live_path, std::fs::Permissions::from_mode(0o700))
                        .unwrap();
                    let marker = bin_dir.join("penatia-agent.prev.tmp-0123456789abcdef");
                    std::fs::write(&marker, b"keep-journal-marker").unwrap();

                    let ident = inspect_install_readonly(&live_path, Some(&live_path)).unwrap();
                    let staging = StagingDir::open_in(&bin_dir).unwrap();
                    let staged_path = staging.path().join(staged_name);
                    std::fs::write(&staged_path, &new_bytes).unwrap();
                    std::fs::set_permissions(&staged_path, std::fs::Permissions::from_mode(0o700))
                        .unwrap();
                    let new_sha = super::super::state::sha256_file(&staged_path).unwrap().0;

                    let idir_fd = open_dir_nofollow_checked(&bin_dir, false, false).unwrap();
                    let cdir_fd = open_dir_nofollow_checked(&cfg_dir, false, true).unwrap();
                    let tmp_name = generate_backup_tmp_name();
                    let mut st = UpdateStateFile::empty(
                        live_path.to_string_lossy().into_owned(),
                        Some(ident.image.sha256.clone()),
                    );
                    st.charge_attempt(Version(0, 2, 1), Version(0, 2, 0), 1000)
                        .unwrap();
                    st.backup_tmp = Some(BackupTempRecord {
                        name: tmp_name.clone(),
                        version: "0.2.0".into(),
                        sha256: ident.image.sha256.clone(),
                        size: old_bytes.len() as u32,
                        dev: None,
                        ino: None,
                    });
                    save_state(&cdir_fd, &st).unwrap();
                    let backup = prepare_backup_tmp(
                        &idir_fd,
                        "penatia-agent",
                        &tmp_name,
                        &ident.image,
                        Version(0, 2, 0),
                        force_copy,
                    )
                    .unwrap();
                    if force_copy {
                        assert_ne!(backup.ino, ident.image.ino);
                    } else {
                        assert_eq!(backup.ino, ident.image.ino);
                    }
                    if let Some(ref mut bt) = st.backup_tmp {
                        bt.dev = Some(backup.dev);
                        bt.ino = Some(backup.ino);
                    }
                    save_state(&cdir_fd, &st).unwrap();
                    let pre_intent_bytes = std::fs::read(cfg_dir.join(STATE_FILE_NAME)).unwrap();

                    // Promote backup_tmp -> .prev and sync install dir, then fault
                    // the real atomic writer on install-intent `save_state`!
                    let mut ops = RealOps::open(&bin_dir, "penatia-agent", &cdir_fd, true).unwrap();
                    ops.rename_backup_tmp_to_prev(&backup.tmp_name).unwrap();
                    ops.sync_install_dir().unwrap();
                    let mut intent_st = st.clone();
                    intent_st.backup_tmp = None;
                    intent_st.backup = Some(backup.meta.clone());
                    intent_st.pending = Some(PendingMeta {
                        phase: PendingPhase::Install,
                        from: "0.2.0".into(),
                        to: "0.2.1".into(),
                        sha256: new_sha,
                        abandoned_sha256: None,
                        started_at: 1000,
                        deadline: 1600,
                        starts: 0,
                        reason: None,
                    });
                    let mut hits = 0usize;
                    assert!(
                        save_state_with_fault(
                            &cdir_fd,
                            &intent_st,
                            fault,
                            preserve_tmp,
                            &mut hits,
                        )
                        .is_err()
                    );
                    assert_eq!(hits, 1, "fault {fault:?} MUST fire exactly once");
                    drop(cdir_fd);

                    // For `SyncParentAfterRename`, verify the new journal IS visible on
                    // disk immediately, then simulate Outcome B (unsynced rename lost)
                    // when `rename_survived == false`!
                    if fault == AtomicWriteFault::SyncParentAfterRename {
                        let check_fd = open_dir_nofollow_checked(&cfg_dir, false, true).unwrap();
                        let StateLoad::Loaded(vis) =
                            load_state(&check_fd, &live_path.to_string_lossy())
                        else {
                            panic!("visible renamed journal must be valid");
                        };
                        assert!(
                            vis.pending.is_some(),
                            "SyncParentAfterRename must leave visible new journal on disk"
                        );
                        if !rename_survived {
                            std::fs::write(cfg_dir.join(STATE_FILE_NAME), &pre_intent_bytes)
                                .unwrap();
                        }
                    }

                    // Reload from a FRESH directory handle and replay recovery
                    // INCLUDING a second interruption during recovery save!
                    let fresh_cfg = open_dir_nofollow_checked(&cfg_dir, false, true).unwrap();
                    let StateLoad::Loaded(mut loaded) =
                        load_state(&fresh_cfg, &live_path.to_string_lossy())
                    else {
                        panic!("fresh handle load_state failed after {fault:?}");
                    };
                    if rename_survived {
                        assert!(loaded.pending.is_some());
                        // Second interruption: fail journal save inside recovery AFTER unlink_prev!
                        let mut crash2 = FaultRealOps::wrap_with_journal_fault(
                            RealOps::open(&bin_dir, "penatia-agent", &fresh_cfg, false).unwrap(),
                            1100,
                            1,
                            AtomicWriteFault::Rename,
                            false,
                        );
                        assert!(matches!(
                            run_boot_recovery(&mut crash2, Version(0, 2, 0), &mut loaded),
                            BootOutcome::ManualRequired {
                                code: ReasonCode::Io,
                                ..
                            }
                        ));
                        assert_eq!(crash2.fault_hits, 1);
                        assert!(!bin_dir.join(PREV_FILE_NAME).exists());
                    } else {
                        assert!(loaded.pending.is_none());
                        reconcile_interrupted_backup_before_eligibility(
                            &bin_dir,
                            "penatia-agent",
                            &fresh_cfg,
                            &mut loaded,
                            Version(0, 2, 0),
                        )
                        .unwrap();
                    }

                    // Final clean boot from another fresh handle finishes cleanly!
                    let fresh_cfg2 = open_dir_nofollow_checked(&cfg_dir, false, true).unwrap();
                    let StateLoad::Loaded(mut final_st) =
                        load_state(&fresh_cfg2, &live_path.to_string_lossy())
                    else {
                        panic!("journal unreadable on final boot after {fault:?}");
                    };
                    let mut final_ops = FaultRealOps::wrap(
                        RealOps::open(&bin_dir, "penatia-agent", &fresh_cfg2, false).unwrap(),
                        1150,
                        None,
                    );
                    let final_out =
                        run_boot_recovery(&mut final_ops, Version(0, 2, 0), &mut final_st);
                    assert!(matches!(final_out, BootOutcome::Ready { .. }));
                    assert_eq!(std::fs::read(&live_path).unwrap(), old_bytes);
                    assert!(!bin_dir.join(PREV_FILE_NAME).exists());
                    assert!(final_st.backup.is_none());
                    assert!(final_st.backup_tmp.is_none());
                    assert!(final_st.pending.is_none());
                    assert!(inspect_install_readonly(&live_path, Some(&live_path)).is_ok());
                    assert_eq!(std::fs::read(&marker).unwrap(), b"keep-journal-marker");
                }

                // Part B: Restore-intent `save_journal` boundary inside
                // `run_restore_backup` via `FaultRealOps::wrap_with_journal_fault`!
                for &rename_survived in if fault == AtomicWriteFault::SyncParentAfterRename {
                    &[true, false][..]
                } else {
                    &[false][..]
                } {
                    let (_tmp, root) = canonical_temp();
                    let bin_dir = root.join("bin");
                    let cfg_dir = root.join("cfg");
                    std::fs::create_dir_all(&bin_dir).unwrap();
                    std::fs::create_dir_all(&cfg_dir).unwrap();
                    std::fs::set_permissions(&bin_dir, std::fs::Permissions::from_mode(0o700))
                        .unwrap();
                    std::fs::set_permissions(&cfg_dir, std::fs::Permissions::from_mode(0o700))
                        .unwrap();

                    let live_path = bin_dir.join("penatia-agent");
                    std::fs::write(&live_path, &old_bytes).unwrap();
                    std::fs::set_permissions(&live_path, std::fs::Permissions::from_mode(0o700))
                        .unwrap();
                    let ident = inspect_install_readonly(&live_path, Some(&live_path)).unwrap();
                    let staging = StagingDir::open_in(&bin_dir).unwrap();
                    let staged_path = staging.path().join(staged_name);
                    std::fs::write(&staged_path, &new_bytes).unwrap();
                    std::fs::set_permissions(&staged_path, std::fs::Permissions::from_mode(0o700))
                        .unwrap();
                    let staged_meta = std::fs::metadata(&staged_path).unwrap();
                    let new_sha = super::super::state::sha256_file(&staged_path).unwrap().0;

                    let idir_fd = open_dir_nofollow_checked(&bin_dir, false, false).unwrap();
                    let cdir_fd = open_dir_nofollow_checked(&cfg_dir, false, true).unwrap();
                    let tmp_name = generate_backup_tmp_name();
                    let mut st = UpdateStateFile::empty(
                        live_path.to_string_lossy().into_owned(),
                        Some(ident.image.sha256.clone()),
                    );
                    st.charge_attempt(Version(0, 2, 1), Version(0, 2, 0), 1000)
                        .unwrap();
                    let backup = prepare_backup_tmp(
                        &idir_fd,
                        "penatia-agent",
                        &tmp_name,
                        &ident.image,
                        Version(0, 2, 0),
                        force_copy,
                    )
                    .unwrap();
                    let mut commit_ops = FaultRealOps::wrap(
                        RealOps::open(&bin_dir, "penatia-agent", &cdir_fd, true).unwrap(),
                        1000,
                        None,
                    );
                    assert_eq!(
                        run_commit_swap(
                            &mut commit_ops,
                            &mut st,
                            &ident.image,
                            staged_name,
                            staged_meta.dev(),
                            staged_meta.ino(),
                            new_bytes.len() as u32,
                            &new_sha,
                            &backup.tmp_name,
                            backup.dev,
                            backup.ino,
                            &backup.meta,
                            Version(0, 2, 0),
                            Version(0, 2, 1),
                            600,
                        ),
                        CommitOutcome::SwappedExec
                    );
                    let mut boot_ops = FaultRealOps::wrap(
                        RealOps::open(&bin_dir, "penatia-agent", &cdir_fd, false).unwrap(),
                        1100,
                        None,
                    );
                    for s in 1..=MAX_PROBATION_STARTS {
                        let out = run_boot_recovery(&mut boot_ops, Version(0, 2, 1), &mut st);
                        assert!(
                            matches!(out, BootOutcome::Probation { starts, .. } if starts == s)
                        );
                    }
                    let pre_restore_bytes = std::fs::read(cfg_dir.join(STATE_FILE_NAME)).unwrap();

                    // 4th boot triggers `run_restore_backup` and faults inside
                    // `write_atomic_private` on the Restore-intent save!
                    let mut fault_restore = FaultRealOps::wrap_with_journal_fault(
                        RealOps::open(&bin_dir, "penatia-agent", &cdir_fd, false).unwrap(),
                        1100,
                        1,
                        fault,
                        preserve_tmp,
                    );
                    assert!(matches!(
                        run_boot_recovery(&mut fault_restore, Version(0, 2, 1), &mut st),
                        BootOutcome::ManualRequired {
                            code: ReasonCode::Io,
                            ..
                        }
                    ));
                    assert_eq!(
                        fault_restore.fault_hits, 1,
                        "restore journal fault {fault:?} MUST fire exactly once"
                    );
                    drop(cdir_fd);

                    if fault == AtomicWriteFault::SyncParentAfterRename {
                        let check_fd = open_dir_nofollow_checked(&cfg_dir, false, true).unwrap();
                        let StateLoad::Loaded(vis) =
                            load_state(&check_fd, &live_path.to_string_lossy())
                        else {
                            panic!("visible restore-intent journal must load");
                        };
                        assert_eq!(
                            vis.pending.as_ref().map(|p| p.phase),
                            Some(PendingPhase::Restore)
                        );
                        if !rename_survived {
                            std::fs::write(cfg_dir.join(STATE_FILE_NAME), &pre_restore_bytes)
                                .unwrap();
                        }
                    }

                    // Fresh handle reload -> inject a second interruption on the
                    // finalization save AFTER `.prev -> live` rename, then confirm
                    // final boot finishes `RolledBack` cleanly!
                    let fresh1 = open_dir_nofollow_checked(&cfg_dir, false, true).unwrap();
                    let StateLoad::Loaded(mut st_r1) =
                        load_state(&fresh1, &live_path.to_string_lossy())
                    else {
                        panic!("fresh handle load_state failed after restore {fault:?}");
                    };
                    // In `run_restore_backup`, save #1 is Restore intent and save #2 is finalize!
                    let mut crash_fin = FaultRealOps::wrap_with_journal_fault(
                        RealOps::open(&bin_dir, "penatia-agent", &fresh1, false).unwrap(),
                        1150,
                        2,
                        AtomicWriteFault::SyncTmp,
                        true,
                    );
                    assert!(matches!(
                        run_boot_recovery(&mut crash_fin, Version(0, 2, 1), &mut st_r1),
                        BootOutcome::ManualRequired {
                            code: ReasonCode::Io,
                            ..
                        }
                    ));
                    assert_eq!(crash_fin.fault_hits, 1);
                    assert_eq!(std::fs::read(&live_path).unwrap(), old_bytes);

                    let fresh2 = open_dir_nofollow_checked(&cfg_dir, false, true).unwrap();
                    let StateLoad::Loaded(mut st_r2) =
                        load_state(&fresh2, &live_path.to_string_lossy())
                    else {
                        panic!("journal unreadable after finalize fault");
                    };
                    let mut clean_ops = FaultRealOps::wrap(
                        RealOps::open(&bin_dir, "penatia-agent", &fresh2, false).unwrap(),
                        1200,
                        None,
                    );
                    assert_eq!(
                        run_boot_recovery(&mut clean_ops, Version(0, 2, 0), &mut st_r2),
                        BootOutcome::Ready {
                            state: UpdateState::RolledBack,
                            subject: Some(Version(0, 2, 1)),
                            code: Some(ReasonCode::Probation),
                        }
                    );
                    assert_eq!(std::fs::read(&live_path).unwrap(), old_bytes);
                    assert!(!bin_dir.join(PREV_FILE_NAME).exists());
                    assert!(st_r2.pending.is_none());
                    assert!(st_r2.backup.is_none());
                }
            }
        }
    }
}
