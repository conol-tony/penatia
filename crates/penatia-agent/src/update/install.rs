//! Atomic binary preparation, self-test, swap, probation watchdog, boot
//! recovery, and offline `--rollback`, built directly on top of [`UpdateOps`].

use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use penatia_wire::release::{
    ReasonCode, ReleaseKeys, SignedRelease, Target, Version, verify_manifest,
};
use rustix::fs::{self as rfs, AtFlags, Mode as RMode, OFlags};

use super::download::{DownloadJob, StagingDir};
use super::state::{
    BackupMeta, CommitOutcome, ImageIdentity, UpdateOps, UpdateStateFile, check_private_file,
    open_dir_nofollow_checked, run_commit_swap, run_restore_backup, save_state, sha256_opened,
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
    pub image: ImageIdentity,
}

/// Returns true iff `name` is an exact managed temp backup filename
/// (`penatia-agent.prev.tmp-<16 lowercase hex>`).
pub fn is_managed_backup_tmp(name: &str) -> bool {
    let Some(hex_part) = name.strip_prefix("penatia-agent.prev.tmp-") else {
        return false;
    };
    penatia_wire::is_hex(hex_part, 16)
}

/// Remove any stray `penatia-agent.prev.tmp-<16-hex>` files left by an
/// interrupted worker or crash. Never touches unrelated files.
pub fn cleanup_stale_backup_tmps(install_dir: &Path) {
    let Ok(dir_fd) = open_dir_nofollow_checked(install_dir, false, false) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(install_dir) else {
        return;
    };
    let mut removed = false;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(s) = name.to_str() else { continue };
        if is_managed_backup_tmp(s) && rfs::unlinkat(&dir_fd, s, AtFlags::empty()).is_ok() {
            removed = true;
        }
    }
    if removed {
        let _ = dir_fd.sync_all();
    }
}

/// Check whether `argv0` (the invoked command path) points to a symlink.
/// On Linux `/proc/self/exe` resolves symlinks, so checking `argv[0]` catches
/// invocations launched through a symlink to `~/.local/bin/penatia-agent`.
fn invoked_via_symlink(argv0: Option<&Path>) -> bool {
    let Some(raw) = argv0 else {
        return false;
    };
    if raw.as_os_str().is_empty() {
        return false;
    }
    // Only inspect paths containing a separator (direct path invocation); bare
    // PATH lookup names are resolved via `current_exe()` and `PATH`.
    if raw.components().count() <= 1 {
        return false;
    }
    let abs = if raw.is_absolute() {
        raw.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(raw)
    } else {
        return true;
    };
    match std::fs::symlink_metadata(&abs) {
        Ok(meta) => meta.file_type().is_symlink(),
        Err(_) => false,
    }
}

/// Pure read-only validation of ownership, permissions, non-root execution,
/// symlink-free ancestor chain, launcher path, and single hard link.
/// Performs ZERO directory creations or file writes (safe for `--update-status`).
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

/// Open and validate the live binary through a trusted directory handle,
/// comparing portable `MetadataExt` (`u64`) device/inode numbers.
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

/// Verify startup device/inode/size still match the on-disk live binary using
/// portable `MetadataExt` (`u64` on both Linux and macOS).
pub fn verify_live_unchanged(ident: &InstallIdentity) -> Result<(), ReasonCode> {
    let dir_fd =
        open_dir_nofollow_checked(&ident.install_dir, false, false).map_err(|_| ReasonCode::Io)?;
    let file = File::from(
        rfs::openat(
            &dir_fd,
            &ident.exe_name,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
            RMode::empty(),
        )
        .map_err(|_| ReasonCode::Swap)?,
    );
    let meta = file.metadata().map_err(|_| ReasonCode::Io)?;
    if !meta.is_file()
        || meta.dev() != ident.image.dev
        || meta.ino() != ident.image.ino
        || meta.len() != ident.image.size
    {
        return Err(ReasonCode::Swap);
    }
    Ok(())
}

/// Check filesystem equality (staging vs install dir) and free space for both
/// the incoming binary and a full copy backup when the existing binary is larger.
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
        // O(1) fd identity check against the exact inode verified by the background
        // worker (avoids synchronously re-hashing up to 32 MiB on the report loop).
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
        if !meta.is_file()
            || meta.uid() != euid
            || (meta.mode() & 0o7022) != 0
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

    // Drain stdout on a short-lived reader thread so a child/descendant holding
    // the pipe open can NEVER block past the deadline.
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

/// Prepare a verified temporary backup `penatia-agent.prev.tmp-<rand>` in the
/// executable directory by hard link or verified copy, confirming the opened
/// live binary still matches `expected_live`.
pub fn prepare_backup_tmp(
    install_dir_fd: &File,
    live_name: &str,
    expected_live: &ImageIdentity,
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
        // Verify hard-linked temp backup actually points to the expected inode!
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
        let tmp_meta = File::from(stat_tmp).metadata().map_err(|_| {
            let _ = rfs::unlinkat(install_dir_fd, &tmp_name, AtFlags::empty());
            ReasonCode::Io
        })?;
        if tmp_meta.dev() != expected_live.dev || tmp_meta.ino() != expected_live.ino {
            let _ = rfs::unlinkat(install_dir_fd, &tmp_name, AtFlags::empty());
            return Err(ReasonCode::Swap);
        }
    }
    install_dir_fd.sync_all().map_err(|_| {
        let _ = rfs::unlinkat(install_dir_fd, &tmp_name, AtFlags::empty());
        ReasonCode::Io
    })?;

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
    pub staged_dev: u64,
    pub staged_ino: u64,
    pub backup_tmp_name: String,
    pub backup_meta: BackupMeta,
    pub job_id: u64,
}

/// Sync completed partial, verify signature + SHA-256 + executable header in a
/// single streaming pass, grant 0700 only after verification, run `--self-test`,
/// and prepare the temporary backup. Runs entirely off the report loop!
#[allow(clippy::too_many_arguments)]
pub fn verify_and_prepare_completed(
    ident: &InstallIdentity,
    keys: &ReleaseKeys,
    signed: SignedRelease,
    partial_file: File,
    staged_name: String,
    current_version: Version,
    self_test_timeout: Duration,
    job_id: u64,
    cancel: &AtomicBool,
) -> Result<PreparedCandidate, ReasonCode> {
    if cancel.load(Ordering::Acquire) {
        return Err(ReasonCode::Gone);
    }
    verify_manifest(keys, &signed).map_err(|_| ReasonCode::Sig)?;
    let staging = StagingDir::open_existing_in(&ident.install_dir).map_err(|_| ReasonCode::Io)?;
    let staged_name = DownloadJob::sync_and_verify_completed(
        partial_file,
        staged_name,
        &signed.manifest,
        &staging,
    )?;

    if cancel.load(Ordering::Acquire) {
        staging.discard(&signed.manifest.sha256);
        return Err(ReasonCode::Gone);
    }

    let ro_fd = rfs::openat(
        staging.dir_fd(),
        &staged_name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
        RMode::empty(),
    )
    .map_err(|_| ReasonCode::Io)?;
    let ro_file = File::from(ro_fd);
    check_private_file(&ro_file, 0o600).map_err(|_| ReasonCode::Io)?;

    // Grant execute permission (0700) ONLY after complete verification.
    let staged_path = staging.path().join(&staged_name);
    ro_file
        .set_permissions(std::fs::Permissions::from_mode(0o700))
        .map_err(|_| ReasonCode::Io)?;
    ro_file.sync_all().map_err(|_| ReasonCode::Io)?;
    let staged_meta = ro_file.metadata().map_err(|_| ReasonCode::Io)?;
    let staged_dev = staged_meta.dev();
    let staged_ino = staged_meta.ino();
    drop(ro_file);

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

    if cancel.load(Ordering::Acquire) {
        staging.discard(&signed.manifest.sha256);
        return Err(ReasonCode::Gone);
    }

    verify_live_unchanged(ident)?;
    let install_dir_fd =
        open_dir_nofollow_checked(&ident.install_dir, false, false).map_err(|_| ReasonCode::Io)?;
    let (backup_tmp_name, backup_meta) = prepare_backup_tmp(
        &install_dir_fd,
        &ident.exe_name,
        &ident.image,
        current_version,
        false,
    )?;

    Ok(PreparedCandidate {
        signed,
        staged_name,
        staged_dev,
        staged_ino,
        backup_tmp_name,
        backup_meta,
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
        &prepared.backup_meta,
        current_version,
        prepared.signed.manifest.version,
        probation_secs,
    )
}

/// Verified backup restoration driven through the shared production
/// [`run_restore_backup`] state machine.
pub fn restore_verified_backup(
    install_dir: &Path,
    exe_name: &str,
    config_dir_fd: &File,
    state: &mut UpdateStateFile,
    expected_live_sha: Option<&str>,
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
/// removal with an absolute monotonic deadline checked under the same mutex
/// so confirmation can NEVER win after expiry even if the watchdog thread is
/// delayed.
pub struct ProbationGate {
    state: Arc<(Mutex<ProbationGateState>, Condvar)>,
}

struct ProbationGateState {
    deadline: Instant,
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
    /// Start the probation watchdog thread with an absolute monotonic deadline
    /// captured BEFORE thread creation. Propagates thread-spawn failure.
    pub fn start<F>(remaining: Duration, on_timeout: F) -> io::Result<Self>
    where
        F: FnOnce() + Send + 'static,
    {
        let deadline = Instant::now() + remaining;
        let state = Arc::new((
            Mutex::new(ProbationGateState {
                deadline,
                decided: false,
                winner: None,
            }),
            Condvar::new(),
        ));
        let bg = Arc::clone(&state);
        std::thread::Builder::new()
            .name("probation-watchdog".into())
            .spawn(move || {
                let (lock, cvar) = &*bg;
                let mut guard = lock.lock().unwrap();
                while !guard.decided {
                    let Some(left) = guard.deadline.checked_duration_since(Instant::now()) else {
                        guard.decided = true;
                        guard.winner = Some(ProbationWinner::TimedOut);
                        drop(guard);
                        on_timeout();
                        return;
                    };
                    let (g, _) = cvar.wait_timeout(guard, left).unwrap();
                    guard = g;
                }
            })?;
        Ok(Self { state })
    }

    /// Attempt to claim the probation outcome. For `Confirmed`, checks the
    /// absolute monotonic deadline under the same mutex so a delayed watchdog
    /// thread cannot allow an expired confirmation to win!
    pub fn try_win(&self, winner: ProbationWinner) -> bool {
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap();
        if guard.decided {
            return false;
        }
        if winner == ProbationWinner::Confirmed && Instant::now() >= guard.deadline {
            return false;
        }
        guard.decided = true;
        guard.winner = Some(winner);
        cvar.notify_all();
        true
    }

    /// Re-arm the gate if durable confirmation journal persistence failed
    /// before reporting `applied`.
    pub fn rollback_claim_on_io_error(&self) {
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap();
        if guard.winner == Some(ProbationWinner::Confirmed) {
            guard.decided = false;
            guard.winner = None;
            cvar.notify_all();
        }
    }

    #[cfg(test)]
    pub fn winner(&self) -> Option<ProbationWinner> {
        self.state.0.lock().unwrap().winner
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
        BootOutcome, MAX_PROBATION_STARTS, StateLoad, load_state, run_boot_recovery,
        run_confirm_probation,
    };
    use penatia_wire::release::UpdateState;
    use std::sync::atomic::AtomicUsize;
    use tempfile::TempDir;

    fn canonical_temp() -> (TempDir, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        (tmp, root)
    }

    /// Fault-injecting wrapper around REAL `RealOps` operating on actual
    /// directories, letting us crash or fail I/O at EVERY persistent boundary!
    struct FaultRealOps<'a> {
        inner: RealOps<'a>,
        now: i64,
        op_count: usize,
        fail_at_op: Option<usize>,
    }

    impl<'a> FaultRealOps<'a> {
        fn wrap(inner: RealOps<'a>, now: i64, fail_at_op: Option<usize>) -> Self {
            Self {
                inner,
                now,
                op_count: 0,
                fail_at_op,
            }
        }
        fn step(&mut self) -> Result<(), ReasonCode> {
            self.op_count += 1;
            if self.fail_at_op == Some(self.op_count) {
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
        fn check_backup_tmp_matches(&self, t: &str, m: &BackupMeta) -> Result<(), ReasonCode> {
            self.inner.check_backup_tmp_matches(t, m)
        }
        fn save_journal(&mut self, state: &UpdateStateFile) -> Result<(), ReasonCode> {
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
    fn probation_expires_without_gateway_and_rejects_expired_confirm_and_clock_rollback() {
        // Forward clock & backward wall-clock jump (returns ZERO, never extends allowance!).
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

        // Watchdog fires with zero gateway replies.
        let fired = Arc::new(AtomicUsize::new(0));
        let f2 = Arc::clone(&fired);
        let gate = ProbationGate::start(Duration::from_millis(30), move || {
            f2.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(fired.load(Ordering::SeqCst), 1);
        assert_eq!(gate.winner(), Some(ProbationWinner::TimedOut));
        assert!(!gate.try_win(ProbationWinner::Confirmed));

        // Deterministic delayed-watchdog test: even if deadline has ALREADY elapsed
        // and the mutex is still undecided, `Confirmed` MUST lose!
        let expired_gate = ProbationGate {
            state: Arc::new((
                Mutex::new(ProbationGateState {
                    deadline: Instant::now() - Duration::from_secs(1),
                    decided: false,
                    winner: None,
                }),
                Condvar::new(),
            )),
        };
        assert!(!expired_gate.try_win(ProbationWinner::Confirmed));
    }

    #[test]
    fn only_one_of_confirm_and_timeout_wins() {
        for _ in 0..20 {
            let fired = Arc::new(AtomicUsize::new(0));
            let f2 = Arc::clone(&fired);
            let gate = ProbationGate::start(Duration::from_millis(10), move || {
                f2.fetch_add(1, Ordering::SeqCst);
            })
            .unwrap();
            let confirmed = gate.try_win(ProbationWinner::Confirmed);
            std::thread::sleep(Duration::from_millis(40));
            let timed_out = fired.load(Ordering::SeqCst);
            assert_eq!(usize::from(confirmed) + timed_out, 1);
        }
    }

    #[test]
    fn real_directory_fault_injection_replays_every_commit_and_recovery_boundary() {
        // Test BOTH hard-link (`force_copy = false`) and copy (`force_copy = true`)
        // backup paths across EVERY persistent fault boundary (ops 1..=8) using the
        // REAL `run_commit_swap`, `run_boot_recovery`, `run_confirm_probation`, and
        // `run_restore_backup` functions on real directories!
        let old_bytes = b"#!/bin/sh\necho penatia-agent 0.2.0\n".to_vec();
        let new_bytes = b"#!/bin/sh\necho penatia-agent 0.2.1\n".to_vec();

        for force_copy in [false, true] {
            for fail_at in 1..=8usize {
                let (_tmp, root) = canonical_temp();
                let bin_dir = root.join("bin");
                let cfg_dir = root.join("cfg");
                std::fs::create_dir_all(&bin_dir).unwrap();
                std::fs::create_dir_all(&cfg_dir).unwrap();
                std::fs::set_permissions(&bin_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
                std::fs::set_permissions(&cfg_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

                let live_path = bin_dir.join("penatia-agent");
                std::fs::write(&live_path, &old_bytes).unwrap();
                std::fs::set_permissions(&live_path, std::fs::Permissions::from_mode(0o700))
                    .unwrap();
                // Untouched pairing credential & Conol config.
                let gw_path = cfg_dir.join("gateway.json");
                let conol_path = cfg_dir.join("conol.json");
                std::fs::write(&gw_path, b"{\"id\":\"keep\"}").unwrap();
                std::fs::write(&conol_path, b"{\"keep\":true}").unwrap();

                let ident = inspect_install_readonly(&live_path, None).unwrap();
                let staging = StagingDir::open_in(&bin_dir).unwrap();
                let staged_name =
                    "stage-0000000000000000000000000000000000000000000000000000000000000001.part";
                let staged_path = staging.path().join(staged_name);
                std::fs::write(&staged_path, &new_bytes).unwrap();
                std::fs::set_permissions(&staged_path, std::fs::Permissions::from_mode(0o700))
                    .unwrap();
                let staged_meta = std::fs::metadata(&staged_path).unwrap();
                let new_sha = super::super::state::sha256_file(&staged_path).unwrap().0;

                let install_dir_fd = open_dir_nofollow_checked(&bin_dir, false, false).unwrap();
                let cfg_dir_fd = open_dir_nofollow_checked(&cfg_dir, false, true).unwrap();
                let (tmp_name, backup_meta) = prepare_backup_tmp(
                    &install_dir_fd,
                    "penatia-agent",
                    &ident.image,
                    Version(0, 2, 0),
                    force_copy,
                )
                .unwrap();

                let mut st = UpdateStateFile::empty(
                    live_path.to_string_lossy().into_owned(),
                    Some(ident.image.sha256.clone()),
                );
                st.charge_attempt(Version(0, 2, 1), Version(0, 2, 0), 1000)
                    .unwrap();
                save_state(&cfg_dir_fd, &st).unwrap();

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
                    &tmp_name,
                    &backup_meta,
                    Version(0, 2, 0),
                    Version(0, 2, 1),
                    600,
                );

                // Verify post-crash disk invariants & clean recovery!
                let live_on_disk = std::fs::read(&live_path).unwrap();
                assert!(
                    live_on_disk == old_bytes || live_on_disk == new_bytes,
                    "live corrupted at fail_at={fail_at} force_copy={force_copy}"
                );
                let running_ver = if live_on_disk == old_bytes {
                    Version(0, 2, 0)
                } else {
                    Version(0, 2, 1)
                };
                if live_on_disk == new_bytes {
                    assert!(
                        matches!(
                            commit_out,
                            CommitOutcome::SwappedExec | CommitOutcome::AmbiguousPostRename(_)
                        ),
                        "post-rename failure must never look like PreRenameFailed"
                    );
                }

                // Reboot recovery from the exact persisted journal on disk!
                let StateLoad::Loaded(mut loaded) =
                    load_state(&cfg_dir_fd, &live_path.to_string_lossy())
                else {
                    panic!("journal unreadable after crash at fail_at={fail_at}");
                };
                let mut boot_ops = FaultRealOps::wrap(
                    RealOps::open(&bin_dir, "penatia-agent", &cfg_dir_fd, false).unwrap(),
                    1100,
                    None,
                );
                let boot_out = run_boot_recovery(&mut boot_ops, running_ver, &mut loaded);
                match boot_out {
                    BootOutcome::Ready { .. } => {
                        assert_eq!(live_on_disk, old_bytes);
                        if !force_copy
                            && live_on_disk == old_bytes
                            && !bin_dir.join(PREV_FILE_NAME).exists()
                        {
                            // Redundant link cleaned -> backup metadata must also be None!
                            assert!(loaded.backup.is_none());
                        }
                    }
                    BootOutcome::Probation { starts: 1, .. } => {
                        assert_eq!(live_on_disk, new_bytes);
                        // Confirming succeeds durably, or restoring returns exact old_bytes.
                        if fail_at % 2 == 0 {
                            run_confirm_probation(&mut boot_ops, &mut loaded, Version(0, 2, 1))
                                .unwrap();
                            assert_eq!(
                                loaded.last.as_ref().unwrap().state,
                                UpdateState::Applied.as_str()
                            );
                        } else {
                            // Simulate 2 more crashing starts -> 4th boot auto-restores old_bytes!
                            for s in 2..=MAX_PROBATION_STARTS {
                                let out =
                                    run_boot_recovery(&mut boot_ops, Version(0, 2, 1), &mut loaded);
                                assert!(
                                    matches!(out, BootOutcome::Probation { starts, .. } if starts == s)
                                );
                            }
                            let out4 =
                                run_boot_recovery(&mut boot_ops, Version(0, 2, 1), &mut loaded);
                            assert!(matches!(out4, BootOutcome::RestoredExec { .. }));
                            assert_eq!(std::fs::read(&live_path).unwrap(), old_bytes);
                            assert!(!bin_dir.join(PREV_FILE_NAME).exists());
                        }
                    }
                    other => {
                        panic!("unexpected boot recovery outcome {other:?} at fail_at={fail_at}")
                    }
                }

                // Pairing credential and Conol config never touched!
                assert_eq!(std::fs::read(&gw_path).unwrap(), b"{\"id\":\"keep\"}");
                assert_eq!(std::fs::read(&conol_path).unwrap(), b"{\"keep\":true}");
                fs_cleanup_marker(&bin_dir);
            }
        }
    }

    fn fs_cleanup_marker(bin_dir: &Path) {
        cleanup_stale_backup_tmps(bin_dir);
        let remaining: Vec<_> = std::fs::read_dir(bin_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_str().is_some_and(is_managed_backup_tmp))
            .collect();
        assert!(remaining.is_empty());
    }
}
