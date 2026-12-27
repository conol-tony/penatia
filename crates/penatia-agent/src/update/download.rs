//! Resumable staged binary downloads in a private 0700 directory on the same
//! filesystem as the installed `penatia-agent` executable.

use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use penatia_wire::release::{
    CHUNK_SIZE, Manifest, ReasonCode, ReleaseError, verify_artifact_reader,
};
use rustix::fs::{self as rfs, AtFlags, FileType, Mode as RMode, OFlags};

use super::state::{ImageIdentity, check_private_file, open_dir_nofollow_checked};

pub const STAGING_DIR_NAME: &str = ".penatia-agent-update";
const STALE_PARTIAL_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Returns true iff `name` is an exact managed partial filename
/// (`stage-<64 lowercase hex>.part`).
pub fn is_managed_partial_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("stage-") else {
        return false;
    };
    let Some(hex_part) = rest.strip_suffix(".part") else {
        return false;
    };
    penatia_wire::is_hex(hex_part, 64)
}

pub struct StagingDir {
    path: PathBuf,
    dir: File,
}

impl StagingDir {
    /// Open (or create) the private 0700 staging directory inside `install_dir`.
    pub fn open_in(install_dir: &Path) -> io::Result<Self> {
        let path = install_dir.join(STAGING_DIR_NAME);
        let dir = open_dir_nofollow_checked(&path, true, true)?;
        Ok(Self { path, dir })
    }

    /// Open an existing private 0700 staging directory without creating it.
    pub fn open_existing_in(install_dir: &Path) -> io::Result<Self> {
        let path = install_dir.join(STAGING_DIR_NAME);
        let dir = open_dir_nofollow_checked(&path, false, true)?;
        Ok(Self { path, dir })
    }

    pub fn dir_fd(&self) -> &File {
        &self.dir
    }

    pub fn dev(&self) -> io::Result<u64> {
        Ok(self.dir.metadata()?.dev())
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

    /// Clean up updater-owned `stage-<64-hex>.part` files that are older than
    /// 7 days or do not match `keep_sha256`. Never removes unrelated files.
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
            if !is_managed_partial_name(name_str) {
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

    /// Remove all managed `stage-<64-hex>.part` files (used on authenticated
    /// removal cleanup). Never touches non-managed files.
    pub fn discard_all_managed(&self) {
        let Ok(entries) = std::fs::read_dir(&self.path) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if is_managed_partial_name(name_str) {
                let _ = rfs::unlinkat(&self.dir, name_str, AtFlags::empty());
            }
        }
        let _ = self.dir.sync_all();
    }

    pub fn discard(&self, sha256: &[u8; 32]) {
        let name = Self::partial_name(sha256);
        let _ = rfs::unlinkat(&self.dir, &name, AtFlags::empty());
    }
}

/// Active resumable download of one verified manifest.
///
/// Opens or resumes in O(1) without synchronously hashing up to 32 MiB on the
/// report loop; complete file sync + SHA-256 + executable header verification
/// runs in a single streaming pass off-thread once all bytes have arrived.
pub struct DownloadJob {
    manifest: Manifest,
    file_name: String,
    file: File,
    offset: u32,
}

impl DownloadJob {
    /// Open or resume a partial file for `manifest` in O(1) time. Discards
    /// unsafe, hard-linked, or oversize partials before creating a fresh 0600
    /// file.
    pub fn open_or_resume(staging: &StagingDir, manifest: Manifest) -> Result<Self, ReasonCode> {
        let file_name = StagingDir::partial_name(&manifest.sha256);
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
                        && file.seek(SeekFrom::End(0)).ok() == Some(meta.len())
                    {
                        return Ok(Self {
                            manifest,
                            file_name,
                            file,
                            offset: meta.len() as u32,
                        });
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
        self.offset = self
            .offset
            .checked_add(expected_len as u32)
            .ok_or(ReasonCode::Size)?;
        Ok(self.offset == self.manifest.size)
    }

    /// Hand off the completed writable handle to the background worker without
    /// blocking the report loop on `fsync` or hashing.
    pub fn into_completed_parts(self) -> Result<(File, String, Manifest), ReasonCode> {
        if self.offset != self.manifest.size {
            return Err(ReasonCode::Size);
        }
        Ok((self.file, self.file_name, self.manifest))
    }

    /// Sync and close a completed partial handle, reopen read-only, verify
    /// complete size, SHA-256, and executable header on disk, and return the
    /// STILL-OPEN verified read-only `File` descriptor + `ImageIdentity` so
    /// downstream `--self-test` and commit never reopen by path without identity
    /// proof (R2-4).
    pub fn sync_and_verify_completed(
        file: File,
        file_name: String,
        manifest: &Manifest,
        staging: &StagingDir,
    ) -> Result<(File, String, ImageIdentity), ReasonCode> {
        file.sync_all().map_err(|_| ReasonCode::Io)?;
        drop(file);

        let ro_fd = rfs::openat(
            staging.dir_fd(),
            &file_name,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NOCTTY,
            RMode::empty(),
        )
        .map_err(|_| ReasonCode::Io)?;
        let ro_file = File::from(ro_fd);
        check_private_file(&ro_file, 0o600).map_err(|_| ReasonCode::Io)?;
        let meta = ro_file.metadata().map_err(|_| ReasonCode::Io)?;
        verify_artifact_reader(manifest, &ro_file).map_err(|err| {
            staging.discard(&manifest.sha256);
            match err {
                ReleaseError::SizeMismatch => ReasonCode::Size,
                ReleaseError::DigestMismatch => ReasonCode::Digest,
                ReleaseError::InvalidExecutableFormat => ReasonCode::Format,
                _ => ReasonCode::Io,
            }
        })?;
        let ident = ImageIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.len(),
            sha256: hex::encode(manifest.sha256),
            nlink: meta.nlink(),
        };
        Ok((ro_file, file_name, ident))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use penatia_wire::release::{Target, Version};
    use proptest::prelude::*;
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;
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

    fn canonical_temp() -> (TempDir, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        (tmp, root)
    }

    proptest! {
        #[test]
        fn resume_across_arbitrary_interruptions_is_exact(
            extra in proptest::collection::vec(any::<u8>(), 0..5000),
            cuts in proptest::collection::vec(1usize..12usize, 1..10),
        ) {
            let (_tmp, root) = canonical_temp();
            let staging = StagingDir::open_in(&root).unwrap();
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
                    let (f, name, m) = job.into_completed_parts().unwrap();
                    let (_ro, name, _id) =
                        DownloadJob::sync_and_verify_completed(f, name, &m, &staging).unwrap();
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
    fn resume_handles_block_boundary_intra_chunk_cuts_corrupt_partial_and_gc() {
        let (_tmp, root) = canonical_temp();
        let staging = StagingDir::open_in(&root).unwrap();

        // Cross the 176,640-byte gateway block cache boundary with arbitrary intra-chunk cuts.
        let payload = make_elf_payload(&vec![0x55u8; 180_000]);
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        let manifest = Manifest::new(
            Version(0, 2, 1),
            Target::LinuxX86_64,
            payload.len() as u32,
            digest,
        )
        .unwrap();

        let p = staging.partial_path(&digest);
        // Simulate an unaligned intra-chunk crash right around 176,640 bytes (176,500 bytes written).
        std::fs::write(&p, &payload[..176_500]).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();

        // Unrelated `stage-notes.part` must NEVER be deleted by gc!
        let unrelated = staging.path().join("stage-notes.part");
        std::fs::write(&unrelated, b"keep me").unwrap();
        let other_digest = [0x99u8; 32];
        let old_managed = staging.partial_path(&other_digest);
        std::fs::write(&old_managed, b"stale").unwrap();

        staging.gc(Some(&digest), SystemTime::now());
        assert!(
            unrelated.exists(),
            "gc must not delete non-digest stage-*.part"
        );
        assert!(
            !old_managed.exists(),
            "gc must clean previous digest partial"
        );

        let mut job = DownloadJob::open_or_resume(&staging, manifest.clone()).unwrap();
        assert_eq!(job.offset(), 176_500);
        assert_eq!(
            job.append_chunk(0, &payload[..CHUNK_SIZE]),
            Err(ReasonCode::Offset)
        );
        assert_eq!(
            job.append_chunk(176_500, &payload[176_500..176_600]),
            Err(ReasonCode::Size)
        );
        while !job.is_complete() {
            let off = job.offset() as usize;
            let end = (off + CHUNK_SIZE).min(payload.len());
            job.append_chunk(off as u32, &payload[off..end]).unwrap();
        }
        let (f, name, m) = job.into_completed_parts().unwrap();
        assert!(DownloadJob::sync_and_verify_completed(f, name, &m, &staging).is_ok());
        assert_eq!(std::fs::read(&p).unwrap(), payload);

        // Corrupt a completed partial on disk -> verify rejects digest and cleans up.
        let mut bad = payload.clone();
        bad[80] ^= 0xff;
        std::fs::write(&p, &bad).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        let job2 = DownloadJob::open_or_resume(&staging, manifest).unwrap();
        assert!(job2.is_complete());
        let (f2, name2, m2) = job2.into_completed_parts().unwrap();
        assert_eq!(
            DownloadJob::sync_and_verify_completed(f2, name2, &m2, &staging).map(|_| ()),
            Err(ReasonCode::Digest)
        );
        assert!(!p.exists());
    }
}
