//! Keep path traversal relative to open directories. O_NOFOLLOW on just the
//! final component would still allow redirecting an engine through a parent.
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

use rustix::fs::{self, AtFlags, FileType, Mode, OFlags};

const LIMIT: u64 = 4096;
const READ: OFlags = OFlags::RDONLY
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOFOLLOW);

pub fn directory(path: &Path, create: bool) -> io::Result<File> {
    if !path.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let flags = READ | OFlags::DIRECTORY;
    let mut dir = fs::open("/", flags, Mode::empty())?;
    for part in path.components() {
        let name = match part {
            Component::RootDir => continue,
            Component::Normal(name) => name,
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        };
        let open = || fs::openat(&dir, name, flags, Mode::empty());
        dir = match open() {
            Err(rustix::io::Errno::NOENT) if create => {
                fs::mkdirat(&dir, name, Mode::RWXU)?;
                open()?
            }
            other => other?,
        };
    }
    Ok(dir.into())
}

pub fn private(file: &File, mode: u32) -> io::Result<()> {
    let meta = file.metadata()?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o7777 != mode {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

pub fn read(dir: &File, name: &str) -> io::Result<Vec<u8>> {
    // Avoid opening special devices. Recheck the opened descriptor below
    // because an atomic replacement can race this lookup.
    let stat = fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let file = File::from(fs::openat(dir, name, READ | OFlags::NOCTTY, Mode::empty())?);
    private(&file, 0o600)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > LIMIT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::new();
    (&file).take(LIMIT).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != meta.len() || file.metadata()?.len() != meta.len() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

pub fn save(dir: &File, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() as u64 > LIMIT {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let tmp = format!(".conol-{:016x}.tmp", rand::random::<u64>());
    let mut file = File::from(fs::openat(
        dir,
        &tmp,
        OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::renameat(dir, &tmp, dir, "conol.json")?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::unlinkat(dir, &tmp, AtFlags::empty());
    }
    result
}
