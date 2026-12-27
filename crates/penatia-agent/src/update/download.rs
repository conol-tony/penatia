//! Resumable staged binary downloads in a private 0700 directory on the same
//! filesystem as the installed `penatia-agent` executable.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use penatia_wire::release::{
    CHUNK_SIZE, Manifest, ReasonCode, ReleaseError, verify_artifact_reader,
};
use rustix::fs::{self as rfs, AtFlags, FileType, Mode as RMode, OFlags};
use sha2::{Digest, Sha256};

use super::state::{check_private_file, open_dir_nofollow};

pub const STAGING_DIR_NAME: &str = ".penatia-agent-update";
const STALE_PARTIAL_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

pub struct StagingDir {
    path: PathBuf,
    dir: File,
}

impl StagingDir {
    pub fn open_in(install_dir: &Path) -> io::Result<Self> {
        let path = install_dir.join(STAGING_DIR_NAME);
        let dir = open_dir_nofollow(&path, true)?;
        let meta = dir.metadata()?;
        let euid = rustix::process::geteuid().as_raw();
        if meta.uid() != euid || (meta.mode() & 0o077) != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(Self { path, dir })
    }

    pub fn dir_fd(&self) -> &File {
        &self.dir
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn partial_name(sha256: &[u8; 32]) -> String {
        format!("stage-{}.part", hex::encode(sha256))
    }

    #[cfg(test)]
    pub fn partial_path(&self, sha256: &[u8; 32]) -> PathBuf {
        self.path.join(Self::partial_name(sha256))
    }

    /// Clean up updater-owned `stage-*.part` files that are older than 7 days
    /// or do not match `keep_sha256`. Never removes unrelated files.
    pub fn gc(&self, keep_sha256: Option<&[u8; 32]>, now: SystemTime) {
        let keep_name = keep_sha256.map(Self::partial_name);
        let Ok(entries) = std::fs::read_dir(&self.path) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !name_str.starts_with("stage-") || !name_str.ends_with(".part") {
                continue;
            }
            if keep_name.as_deref() == Some(name_str) {
                continue;
            }
            let remove = keep_name.is_some()
                || entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| now.duration_since(t).ok())
                    .is_some_and(|age| age > STALE_PARTIAL_AGE);
            if remove {
                let _ = rfs::unlinkat(&self.dir, name_str, AtFlags::empty());
            }
        }
    }

    pub fn discard(&self, sha256: &[u8; 32]) {
        let name = Self::partial_name(sha256);
        let _ = rfs::unlinkat(&self.dir, &name, AtFlags::empty());
    }
}

/// Active resumable download of one verified manifest.
pub struct DownloadJob {
    manifest: Manifest,
    file_name: String,
    file: File,
    offset: u32,
    hasher: Sha256,
}

impl DownloadJob {
    /// Open or resume a partial file for `manifest`. Rehashes any existing
    /// bytes on disk so a crash or reconnect resumes cleanly from actual file
    /// length, and discards corrupt/oversize/unsafe partials.
    pub fn open_or_resume(staging: &StagingDir, manifest: Manifest) -> Result<Self, ReasonCode> {
        let file_name = StagingDir::partial_name(&manifest.sha256);
        // Check if an existing partial is present and safe.
        match rfs::statat(staging.dir_fd(), &file_name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => {
                let valid_file = FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
                    && stat.st_nlink == 1
                    && stat.st_uid == rustix::process::geteuid().as_raw()
                    && (stat.st_mode & 0o7777) == 0o600
                    && stat.st_size >= 0
                    && (stat.st_size as u64) <= u64::from(manifest.size);
                if !valid_file {
                    let _ = rfs::unlinkat(staging.dir_fd(), &file_name, AtFlags::empty());
                } else if let Ok(fd) = rfs::openat(
                    staging.dir_fd(),
                    &file_name,
                    OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
                    RMode::empty(),
                ) {
                    let mut file = File::from(fd);
                    if check_private_file(&file, 0o600).is_ok()
                        && let Ok(meta) = file.metadata()
                        && meta.nlink() == 1
                        && meta.len() <= u64::from(manifest.size)
                    {
                        let mut hasher = Sha256::new();
                        let mut buf = [0u8; 16 * 1024];
                        let mut read_total = 0u64;
                        let mut ok = true;
                        loop {
                            match file.read(&mut buf) {
                                Ok(0) => break,
                                Ok(n) => {
                                    hasher.update(&buf[..n]);
                                    read_total = read_total.saturating_add(n as u64);
                                }
                                Err(_) => {
                                    ok = false;
                                    break;
                                }
                            }
                        }
                        if ok && read_total == meta.len() {
                            return Ok(Self {
                                manifest,
                                file_name,
                                file,
                                offset: read_total as u32,
                                hasher,
                            });
                        }
                    }
                    let _ = rfs::unlinkat(staging.dir_fd(), &file_name, AtFlags::empty());
                }
            }
            Err(rustix::io::Errno::NOENT) => {}
            Err(_) => return Err(ReasonCode::Io),
        }

        // Fresh exclusive 0600 partial file.
        let fd = rfs::openat(
            staging.dir_fd(),
            &file_name,
            OFlags::CREATE | OFlags::EXCL | OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            RMode::RUSR | RMode::WUSR,
        )
        .map_err(|_| ReasonCode::Io)?;
        Ok(Self {
            manifest,
            file_name,
            file: File::from(fd),
            offset: 0,
            hasher: Sha256::new(),
        })
    }

    pub fn offset(&self) -> u32 {
        self.offset
    }

    pub fn is_complete(&self) -> bool {
        self.offset == self.manifest.size
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// Append one verified `au1 data` chunk, enforcing exact offset, exact
    /// expected chunk size (`min(690, size - offset)`), and checked arithmetic.
    pub fn append_chunk(&mut self, offset: u32, bytes: &[u8]) -> Result<bool, ReasonCode> {
        if offset != self.offset {
            return Err(ReasonCode::Offset);
        }
        let remaining = self
            .manifest
            .size
            .checked_sub(self.offset)
            .ok_or(ReasonCode::Size)?;
        let expected_len = remaining.min(CHUNK_SIZE as u32) as usize;
        if bytes.is_empty() || bytes.len() != expected_len {
            return Err(ReasonCode::Size);
        }
        self.file.write_all(bytes).map_err(|_| ReasonCode::Io)?;
        self.hasher.update(bytes);
        self.offset = self
            .offset
            .checked_add(expected_len as u32)
            .ok_or(ReasonCode::Size)?;
        Ok(self.offset == self.manifest.size)
    }

    /// Flush & close writable handle, reopen read-only, and verify complete
    /// size, SHA-256, and executable header on disk.
    pub fn finalize_and_verify(self, staging: &StagingDir) -> Result<String, ReasonCode> {
        if self.offset != self.manifest.size {
            return Err(ReasonCode::Size);
        }
        let running_digest: [u8; 32] = self.hasher.finalize().into();
        if running_digest != self.manifest.sha256 {
            staging.discard(&self.manifest.sha256);
            return Err(ReasonCode::Digest);
        }
        self.file.sync_all().map_err(|_| ReasonCode::Io)?;
        drop(self.file);

        let ro_fd = rfs::openat(
            staging.dir_fd(),
            &self.file_name,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
            RMode::empty(),
        )
        .map_err(|_| ReasonCode::Io)?;
        let ro_file = File::from(ro_fd);
        check_private_file(&ro_file, 0o600).map_err(|_| ReasonCode::Io)?;
        verify_artifact_reader(&self.manifest, ro_file).map_err(|err| {
            staging.discard(&self.manifest.sha256);
            match err {
                ReleaseError::SizeMismatch => ReasonCode::Size,
                ReleaseError::DigestMismatch => ReasonCode::Digest,
                ReleaseError::InvalidExecutableFormat => ReasonCode::Format,
                _ => ReasonCode::Io,
            }
        })?;
        Ok(self.file_name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use penatia_wire::release::{Target, Version};
    use proptest::prelude::*;
    use tempfile::TempDir;

    fn make_elf_payload(body: &[u8]) -> Vec<u8> {
        let mut out = vec![0u8; 64];
        out[0..4].copy_from_slice(b"\x7fELF");
        out[4] = 2;
        out[5] = 1;
        out[6] = 1;
        out[16..18].copy_from_slice(&3u16.to_le_bytes());
        out[18..20].copy_from_slice(&62u16.to_le_bytes());
        out.extend_from_slice(body);
        out
    }

    proptest! {
        #[test]
        fn resume_across_arbitrary_interruptions_is_exact(
            extra in proptest::collection::vec(any::<u8>(), 0..5000),
            cuts in proptest::collection::vec(1usize..12usize, 1..10),
        ) {
            let tmp = TempDir::new().unwrap();
            let staging = StagingDir::open_in(tmp.path()).unwrap();
            let payload = make_elf_payload(&extra);
            let digest: [u8; 32] = Sha256::digest(&payload).into();
            let manifest = Manifest::new(
                Version(0, 2, 1),
                Target::LinuxX86_64,
                payload.len() as u32,
                digest,
            ).unwrap();

            let mut cut_iter = cuts.into_iter().cycle();
            loop {
                let mut job = DownloadJob::open_or_resume(&staging, manifest.clone()).unwrap();
                let chunks_before_drop = cut_iter.next().unwrap();
                let mut done = job.is_complete();
                for _ in 0..chunks_before_drop {
                    if done {
                        break;
                    }
                    let off = job.offset() as usize;
                    let end = (off + CHUNK_SIZE).min(payload.len());
                    done = job.append_chunk(off as u32, &payload[off..end]).unwrap();
                }
                if done {
                    let name = job.finalize_and_verify(&staging).unwrap();
                    let on_disk = std::fs::read(staging.path().join(name)).unwrap();
                    prop_assert_eq!(on_disk, payload);
                    break;
                }
                // Drop job to simulate abrupt disconnect/crash.
                drop(job);
            }
        }
    }

    #[test]
    fn resume_handles_corrupt_partial_and_unaligned_restart() {
        let tmp = TempDir::new().unwrap();
        let staging = StagingDir::open_in(tmp.path()).unwrap();
        let payload = make_elf_payload(&[0x55; 1500]);
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        let manifest = Manifest::new(
            Version(0, 2, 1),
            Target::LinuxX86_64,
            payload.len() as u32,
            digest,
        )
        .unwrap();

        // Pre-populate an unaligned partial (100 bytes) -> resumes from 100.
        let p = staging.partial_path(&digest);
        std::fs::write(&p, &payload[..100]).unwrap();
        std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        let mut job = DownloadJob::open_or_resume(&staging, manifest.clone()).unwrap();
        assert_eq!(job.offset(), 100);
        // Wrong offset rejected.
        assert_eq!(
            job.append_chunk(0, &payload[..CHUNK_SIZE]),
            Err(ReasonCode::Offset)
        );
        // Wrong length rejected.
        assert_eq!(
            job.append_chunk(100, &payload[100..200]),
            Err(ReasonCode::Size)
        );
        while !job.is_complete() {
            let off = job.offset() as usize;
            let end = (off + CHUNK_SIZE).min(payload.len());
            job.append_chunk(off as u32, &payload[off..end]).unwrap();
        }
        assert!(job.finalize_and_verify(&staging).is_ok());

        // Corrupt a completed partial on disk -> re-opening and finalizing rejects digest and cleans up.
        let mut bad = payload.clone();
        bad[80] ^= 0xff;
        std::fs::write(&p, &bad).unwrap();
        std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        let job2 = DownloadJob::open_or_resume(&staging, manifest).unwrap();
        assert!(job2.is_complete());
        assert_eq!(job2.finalize_and_verify(&staging), Err(ReasonCode::Digest));
        assert!(!p.exists());
    }
}
