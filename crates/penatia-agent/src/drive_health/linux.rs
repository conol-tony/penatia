//! Linux sysfs inventory, mount topology, root export reader, smartctl, and hwmon fallback.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use penatia_plugin_host_monitor::drive::{
    Bus, DriveRecord, DriveState, Kind, MAX_DRIVES_PER_SWEEP, MAX_MOUNTS, MAX_SAFE_INT, Metrics,
    Reason, Source, is_valid_mount, is_valid_node, sanitize_model, sanitize_sn,
};

use super::run::{self, CMD_TIMEOUT, MAX_STDOUT, RunError};
use super::smartctl::{self, SmartRead};
use super::{Config, IdentityInput, assign_ids};

const EXPORT_MAX_BYTES: u64 = 1024 * 1024;
const EXPORT_MAX_AGE_SECS: u64 = 900;
const MAX_TOPOLOGY_DEPTH: usize = 8;
const MAX_TOPOLOGY_NODES: usize = 64;

#[derive(Clone, Debug)]
pub struct SysfsDisk {
    pub node: String,
    pub bus: Bus,
    pub kind: Kind,
    pub cap: Option<u64>,
    pub wwid: Option<String>,
    pub model: Option<String>,
    pub serial: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountEntry {
    pub major: u32,
    pub minor: u32,
    pub mount_point: String,
    pub fstype: String,
    pub source: String,
}

fn read_trimmed(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn read_required_attr(path: &Path) -> std::io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(raw) => Ok(Some(raw.trim().to_owned())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn read_vpd_pg80(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    let slice = if bytes.len() >= 4 && bytes[1] == 0x80 {
        let len = usize::from(bytes[3]);
        let end = (4 + len).min(bytes.len());
        &bytes[4..end]
    } else {
        &bytes[..]
    };
    let text = std::str::from_utf8(slice).ok()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn is_mmc_hardware_area(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("mmcblk") else {
        return false;
    };
    let digits_end = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits_end == 0 {
        return false;
    }
    let suffix = &rest[digits_end..];
    suffix
        .strip_prefix("boot")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        || suffix == "rpmb"
}

fn skip_block_name(name: &str) -> bool {
    name.starts_with("loop")
        || name.starts_with("ram")
        || name.starts_with("zram")
        || name.starts_with("sr")
        || name.starts_with("dm-")
        || name.starts_with("md")
        || is_mmc_hardware_area(name)
}

fn detect_bus(node: &str, device_path: &Path) -> Bus {
    if node.starts_with("nvme") {
        return Bus::Nvme;
    }
    let resolved = fs::canonicalize(device_path)
        .or_else(|_| fs::read_link(device_path))
        .unwrap_or_else(|_| device_path.to_path_buf());
    let path_str = resolved.to_string_lossy();
    if path_str.contains("/usb") {
        Bus::Usb
    } else if node.starts_with("mmcblk") {
        Bus::Mmc
    } else if node.starts_with("vd") || path_str.contains("/virtio") {
        Bus::Virtual
    } else if path_str.contains("/sas") || path_str.contains("/end_device-") {
        Bus::Sas
    } else if path_str.contains("/ata") {
        Bus::Sata
    } else {
        Bus::Other
    }
}

/// Enumerate physical whole-disk block devices under `<root>/sys/block`.
/// Propagates directory and required-attribute I/O failures so a broken sysfs
/// scan emits `ScanState::Error` rather than falsely retiring drives.
pub fn scan_sysfs(root: &Path) -> std::io::Result<Vec<SysfsDisk>> {
    let block_dir = root.join("sys/block");
    let mut disks = Vec::new();
    for entry in fs::read_dir(&block_dir)? {
        let entry = entry?;
        let Some(node) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if skip_block_name(&node) {
            continue;
        }
        let path = entry.path();
        let dev_path = path.join("device");
        match fs::metadata(&dev_path) {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        }
        if !is_valid_node(&node) {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "invalid block device node name",
            ));
        }
        let removable = read_required_attr(&path.join("removable"))?.ok_or_else(|| {
            std::io::Error::new(ErrorKind::InvalidData, "missing sysfs removable attribute")
        })?;
        match removable.as_str() {
            "0" => {}
            "1" => continue,
            _ => {
                return Err(std::io::Error::new(
                    ErrorKind::InvalidData,
                    "invalid sysfs removable attribute",
                ));
            }
        }
        let size_str = read_required_attr(&path.join("size"))?.ok_or_else(|| {
            std::io::Error::new(ErrorKind::InvalidData, "missing sysfs size attribute")
        })?;
        let sectors = size_str
            .parse::<u64>()
            .map_err(|_| std::io::Error::new(ErrorKind::InvalidData, "invalid sysfs size"))?;
        if sectors == 0 {
            continue;
        }
        let cap = sectors
            .checked_mul(512)
            .filter(|&c| c > 0 && c <= MAX_SAFE_INT);
        let kind = match read_trimmed(&path.join("queue/rotational")).as_deref() {
            Some("0") => Kind::Ssd,
            Some("1") => Kind::Hdd,
            _ => Kind::Unknown,
        };
        let bus = detect_bus(&node, &dev_path);
        let wwid =
            read_trimmed(&path.join("wwid")).or_else(|| read_trimmed(&dev_path.join("wwid")));
        let model = read_trimmed(&dev_path.join("model"));
        let serial = read_trimmed(&dev_path.join("serial"))
            .or_else(|| read_vpd_pg80(&dev_path.join("vpd_pg80")));

        disks.push(SysfsDisk {
            node,
            bus,
            kind,
            cap,
            wwid,
            model,
            serial,
        });
    }
    disks.sort_by(|a, b| a.node.cmp(&b.node));
    Ok(disks)
}

fn unescape_mountinfo(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1..i + 4]
                .iter()
                .all(|b| (b'0'..=b'7').contains(b))
        {
            let val =
                ((bytes[i + 1] - b'0') << 6) | ((bytes[i + 2] - b'0') << 3) | (bytes[i + 3] - b'0');
            out.push(val);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_skipped_fs(fstype: &str) -> bool {
    matches!(
        fstype,
        "proc"
            | "sysfs"
            | "devtmpfs"
            | "devpts"
            | "tmpfs"
            | "cgroup"
            | "cgroup2"
            | "pstore"
            | "securityfs"
            | "debugfs"
            | "tracefs"
            | "configfs"
            | "fusectl"
            | "hugetlbfs"
            | "mqueue"
            | "autofs"
            | "overlay"
            | "squashfs"
            | "ramfs"
            | "nsfs"
            | "efivarfs"
            | "bpf"
            | "binfmt_misc"
            | "rpc_pipefs"
            | "nfs"
            | "nfs4"
            | "cifs"
            | "smb3"
            | "fuse"
            | "zfs"
            | "virtiofs"
            | "9p"
    ) || fstype.starts_with("fuse.")
}

fn is_skipped_mount_point(mp: &str) -> bool {
    for prefix in ["/proc", "/sys", "/dev", "/run"] {
        if mp == prefix || mp.starts_with(&format!("{prefix}/")) {
            return true;
        }
    }
    false
}

/// Pure `/proc/self/mountinfo` parser.
pub fn parse_mountinfo(text: &str) -> Vec<MountEntry> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Some((pre, post)) = line.split_once(" - ") else {
            continue;
        };
        let pre_fields: Vec<&str> = pre.split(' ').collect();
        let post_fields: Vec<&str> = post.split(' ').collect();
        if pre_fields.len() < 5 || post_fields.len() < 2 {
            continue;
        }
        let Some((maj_s, min_s)) = pre_fields[2].split_once(':') else {
            continue;
        };
        let (Ok(major), Ok(minor)) = (maj_s.parse::<u32>(), min_s.parse::<u32>()) else {
            continue;
        };
        let mount_point = unescape_mountinfo(pre_fields[4]);
        let fstype = post_fields[0].to_owned();
        let source = unescape_mountinfo(post_fields[1]);
        if is_skipped_fs(&fstype) || is_skipped_mount_point(&mount_point) {
            continue;
        }
        out.push(MountEntry {
            major,
            minor,
            mount_point,
            fstype,
            source,
        });
    }
    out
}

fn find_partition_parent(root: &Path, node_name: &str) -> Option<String> {
    let class_entry = root.join("sys/class/block").join(node_name);
    if class_entry.join("partition").exists()
        && let Ok(canon) = fs::canonicalize(&class_entry)
        && let Some(parent) = canon
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
    {
        return Some(parent.to_owned());
    }
    if let Ok(entries) = fs::read_dir(root.join("sys/block")) {
        for entry in entries.flatten() {
            let candidate = entry.path().join(node_name);
            if candidate.join("partition").exists()
                && let Some(parent) = entry.file_name().to_str()
            {
                return Some(parent.to_owned());
            }
        }
    }
    None
}

fn resolve_to_whole_disks(
    root: &Path,
    node_name: &str,
    node_sysfs_path: Option<&Path>,
    inventory: &HashSet<&str>,
    depth: usize,
    visited: &mut HashSet<String>,
    out: &mut BTreeSet<String>,
) {
    if depth > MAX_TOPOLOGY_DEPTH || visited.len() >= MAX_TOPOLOGY_NODES {
        return;
    }
    if !visited.insert(node_name.to_owned()) {
        return;
    }
    if inventory.contains(node_name) {
        out.insert(node_name.to_owned());
        return;
    }

    if let Some(sys_path) = node_sysfs_path
        && sys_path.join("partition").exists()
        && let Some(parent) = sys_path.parent()
        && let Some(parent_name) = parent.file_name().and_then(|n| n.to_str())
    {
        resolve_to_whole_disks(
            root,
            parent_name,
            Some(parent),
            inventory,
            depth + 1,
            visited,
            out,
        );
        return;
    }

    let block_path = root.join("sys/block").join(node_name);
    let slaves_dir = node_sysfs_path
        .map(|p| p.join("slaves"))
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| block_path.join("slaves"));

    if let Ok(entries) = fs::read_dir(&slaves_dir) {
        let mut had_slaves = false;
        for entry in entries.flatten() {
            if let Some(slave_name) = entry.file_name().to_str() {
                had_slaves = true;
                let slave_sys = fs::canonicalize(entry.path()).ok();
                resolve_to_whole_disks(
                    root,
                    slave_name,
                    slave_sys.as_deref(),
                    inventory,
                    depth + 1,
                    visited,
                    out,
                );
            }
        }
        if had_slaves {
            return;
        }
    }

    if let Some(parent) = find_partition_parent(root, node_name) {
        let parent_sys = root.join("sys/block").join(&parent);
        resolve_to_whole_disks(
            root,
            &parent,
            parent_sys.exists().then_some(parent_sys.as_path()),
            inventory,
            depth + 1,
            visited,
            out,
        );
    }
}

fn source_dev_name(root: &Path, source: &str) -> Option<String> {
    let rel = source.strip_prefix('/')?;
    let candidate = root.join(rel);
    let resolved = fs::canonicalize(&candidate).unwrap_or(candidate);
    resolved.file_name()?.to_str().map(str::to_owned)
}

fn btrfs_member_devices(root: &Path, source: &str) -> Vec<String> {
    let Some(dev_name) = source_dev_name(root, source) else {
        return Vec::new();
    };
    let btrfs_root = root.join("sys/fs/btrfs");
    let Ok(fsids) = fs::read_dir(&btrfs_root) else {
        return Vec::new();
    };
    for fsid in fsids.flatten() {
        let devices_dir = fsid.path().join("devices");
        let Ok(devs) = fs::read_dir(&devices_dir) else {
            continue;
        };
        let names: Vec<String> = devs
            .flatten()
            .filter_map(|d| d.file_name().to_str().map(str::to_owned))
            .collect();
        if names.iter().any(|n| n == &dev_name) {
            return names;
        }
    }
    Vec::new()
}

/// Map mount points to `(backs_root, sorted_other_mounts)` keyed by whole-disk node name.
pub fn map_mounts(
    root: &Path,
    mounts: &[MountEntry],
    inventory_nodes: &[String],
) -> HashMap<String, (bool, Vec<String>)> {
    let inventory: HashSet<&str> = inventory_nodes.iter().map(String::as_str).collect();
    let mut result: HashMap<String, (bool, BTreeSet<String>)> = HashMap::new();

    for entry in mounts {
        let mut backing = BTreeSet::new();
        let mut visited = HashSet::new();

        if entry.fstype == "btrfs" {
            let members = btrfs_member_devices(root, &entry.source);
            for member in members {
                resolve_to_whole_disks(
                    root,
                    &member,
                    None,
                    &inventory,
                    0,
                    &mut visited,
                    &mut backing,
                );
            }
        } else if entry.major > 0 {
            let dev_block = root
                .join("sys/dev/block")
                .join(format!("{}:{}", entry.major, entry.minor));
            if let Ok(canon) = fs::canonicalize(&dev_block)
                && let Some(name) = canon.file_name().and_then(|n| n.to_str())
            {
                resolve_to_whole_disks(
                    root,
                    name,
                    Some(&canon),
                    &inventory,
                    0,
                    &mut visited,
                    &mut backing,
                );
            }
        }

        for disk in backing {
            let slot = result
                .entry(disk)
                .or_insert_with(|| (false, BTreeSet::new()));
            if entry.mount_point == "/" {
                slot.0 = true;
            } else if is_valid_mount(&entry.mount_point) {
                slot.1.insert(entry.mount_point.clone());
            }
        }
    }

    result
        .into_iter()
        .map(|(k, (is_root, set))| (k, (is_root, set.into_iter().collect())))
        .collect()
}

/// Read temperature from sysfs hwmon for **non-rotational drives only** (never wakes HDDs).
pub fn read_hwmon_temp(root: &Path, node: &str, kind: Kind) -> Option<f64> {
    if kind != Kind::Ssd {
        return None;
    }
    let mut dirs = vec![root.join("sys/block").join(node).join("device")];
    if let Some(ctrl) = node
        .strip_prefix("nvme")
        .and_then(|rest| rest.split('n').next())
        && !ctrl.is_empty()
    {
        dirs.push(root.join("sys/class/nvme").join(format!("nvme{ctrl}")));
    }
    for base in dirs {
        let Ok(entries) = fs::read_dir(&base) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if !name.to_string_lossy().starts_with("hwmon") {
                continue;
            }
            let temp_path = entry.path().join("temp1_input");
            if let Some(millic) = read_trimmed(&temp_path).and_then(|s| s.parse::<i64>().ok()) {
                let c = millic as f64 / 1000.0;
                if (-40.0..=150.0).contains(&c) {
                    return Some(c);
                }
            }
        }
    }
    None
}

fn models_match(exp_model: &str, sys_model: &str) -> bool {
    if exp_model == sys_model {
        return true;
    }
    // Libata SCSI INQUIRY truncates ATA models longer than 16 bytes to a fixed 16-byte field.
    if exp_model.len() > 16
        && exp_model
            .as_bytes()
            .get(..16)
            .and_then(|b| std::str::from_utf8(b).ok())
            .map(str::trim)
            == Some(sys_model)
    {
        return true;
    }
    // SAS/SCSI smartctl reports "VENDOR PRODUCT" while sysfs reports "PRODUCT" alone.
    if let Some(prefix) = exp_model.strip_suffix(sys_model)
        && prefix.ends_with(char::is_whitespace)
        && !prefix.trim().is_empty()
    {
        return true;
    }
    false
}

/// Compare export identity against sysfs identity:
/// - Reject whenever comparable serials disagree.
/// - Reject whenever comparable models disagree outside exact equality,
///   libata's fixed 16-byte SCSI INQUIRY truncation, or a whitespace-separated
///   SAS/SCSI vendor+product form.
pub fn export_identity_matches(
    exp_model: Option<&str>,
    exp_serial: Option<&str>,
    sysfs_model: Option<&str>,
    sysfs_serial: Option<&str>,
) -> bool {
    fn norm(s: Option<&str>) -> Option<&str> {
        s.map(str::trim).filter(|v| !v.is_empty())
    }
    if let (Some(es), Some(ss)) = (norm(exp_serial), norm(sysfs_serial))
        && es != ss
    {
        return false;
    }
    if let (Some(em), Some(sm)) = (norm(exp_model), norm(sysfs_model))
        && !models_match(em, sm)
    {
        return false;
    }
    true
}

#[cfg(unix)]
fn open_no_follow(path: &Path) -> Result<File, Reason> {
    use rustix::fs::{Mode, OFlags, open};
    match open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => Ok(File::from(fd)),
        Err(e) if e == rustix::io::Errno::LOOP => Err(Reason::Invalid),
        Err(e) if e == rustix::io::Errno::ACCESS || e == rustix::io::Errno::PERM => {
            Err(Reason::Permission)
        }
        Err(_) => Err(Reason::Invalid),
    }
}

/// Validate and read a root-exported SMART JSON file `<dir>/<node>.json`.
/// Opens once with `O_NOFOLLOW`, validates `fstat` metadata on the open handle,
/// and caps the read to 1 MiB. Returns `None` if the file does not exist.
pub fn read_export_file(
    path: &Path,
    now: SystemTime,
    expected_uid: u32,
    sysfs_model: Option<&str>,
    sysfs_serial: Option<&str>,
) -> Option<Result<(SmartRead, u32), Reason>> {
    // Verify parent directory ownership/mode before reading (protects overridden PENATIA_SMART_DIR).
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        use std::os::unix::fs::MetadataExt;
        match fs::symlink_metadata(parent) {
            Ok(pmeta) => {
                if !pmeta.is_dir() || pmeta.uid() != expected_uid || (pmeta.mode() & 0o022) != 0 {
                    // Only report error if the target file itself exists.
                    return match fs::symlink_metadata(path) {
                        Err(e) if e.kind() == ErrorKind::NotFound => None,
                        _ => Some(Err(Reason::Permission)),
                    };
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => return None,
            Err(_) => return Some(Err(Reason::Permission)),
        }
    }

    match fs::symlink_metadata(path) {
        Ok(m) if !m.file_type().is_file() => return Some(Err(Reason::Invalid)),
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return None,
        Err(_) => return Some(Err(Reason::Permission)),
    }

    #[cfg(unix)]
    let file = match open_no_follow(path) {
        Ok(f) => f,
        Err(r) => return Some(Err(r)),
    };
    #[cfg(not(unix))]
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return None,
        Err(_) => return Some(Err(Reason::Permission)),
    };

    let Ok(meta) = file.metadata() else {
        return Some(Err(Reason::Permission));
    };
    if !meta.file_type().is_file() {
        return Some(Err(Reason::Invalid));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != expected_uid || (meta.mode() & 0o022) != 0 {
            return Some(Err(Reason::Permission));
        }
    }
    #[cfg(not(unix))]
    let _ = expected_uid;

    if meta.len() > EXPORT_MAX_BYTES {
        return Some(Err(Reason::Invalid));
    }
    let mtime = match meta.modified() {
        Ok(t) => t,
        Err(_) => return Some(Err(Reason::ExportStale)),
    };
    let age_secs = match now.duration_since(mtime) {
        Ok(dur) if dur.as_secs() <= EXPORT_MAX_AGE_SECS => dur.as_secs() as u32,
        Err(err) if err.duration() <= std::time::Duration::from_secs(2) => 0,
        _ => return Some(Err(Reason::ExportStale)),
    };
    let mut bytes = Vec::new();
    if file
        .take(EXPORT_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return Some(Err(Reason::Permission));
    }
    if bytes.len() as u64 > EXPORT_MAX_BYTES {
        return Some(Err(Reason::Invalid));
    }
    let smart = smartctl::parse(&bytes);
    if !export_identity_matches(
        smart.model_name.as_deref(),
        smart.serial_number.as_deref(),
        sysfs_model,
        sysfs_serial,
    ) {
        return Some(Err(Reason::ExportMismatch));
    }
    Some(Ok((smart, age_secs)))
}

fn find_smartctl(override_path: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = override_path {
        return (p.is_absolute() && p.is_file()).then(|| p.to_path_buf());
    }
    for candidate in [
        "/usr/sbin/smartctl",
        "/usr/bin/smartctl",
        "/usr/local/sbin/smartctl",
    ] {
        let p = Path::new(candidate);
        if p.is_file() {
            return Some(p.to_path_buf());
        }
    }
    None
}

/// Fill missing SMART temperature from non-rotational hwmon without touching
/// HDDs or adding metrics to sleeping drives.
fn fill_ssd_hwmon_temp(
    root: &Path,
    node: &str,
    kind: Kind,
    state: DriveState,
    metrics: &mut Option<Metrics>,
) {
    if state != DriveState::Ok || kind != Kind::Ssd {
        return;
    }
    let needs_temp = metrics.as_ref().is_none_or(|m| m.temp.is_none());
    if needs_temp && let Some(t) = read_hwmon_temp(root, node, kind) {
        metrics.get_or_insert_with(Metrics::default).temp = Some(t);
    }
}

/// Run a complete Linux drive health sweep (respecting the 90 s total budget).
pub fn sweep(
    g: u32,
    cfg: &Config,
    deadline: Instant,
) -> Result<(Vec<(DriveRecord, Instant)>, bool), Reason> {
    let root = Path::new("/");
    let all_disks = scan_sysfs(root).map_err(|_| Reason::Invalid)?;
    let more_drives = all_disks.len() > usize::from(MAX_DRIVES_PER_SWEEP);

    // Assign IDs across the full inventory before truncation so collisions
    // spanning the 16-drive limit still downgrade consistently.
    let all_id_inputs: Vec<IdentityInput<'_>> = all_disks
        .iter()
        .map(|d| IdentityInput {
            node: &d.node,
            wwid: d.wwid.as_deref(),
            model: d.model.as_deref(),
            serial: d.serial.as_deref(),
            cap: d.cap,
        })
        .collect();
    let all_ids = assign_ids(&all_id_inputs);

    let disks_with_ids: Vec<(SysfsDisk, (String, bool))> = all_disks
        .into_iter()
        .zip(all_ids)
        .take(usize::from(MAX_DRIVES_PER_SWEEP))
        .collect();

    let mount_entries = fs::read_to_string(root.join("proc/self/mountinfo"))
        .map(|text| parse_mountinfo(&text))
        .unwrap_or_default();
    let node_names: Vec<String> = disks_with_ids.iter().map(|(d, _)| d.node.clone()).collect();
    let mount_map = map_mounts(root, &mount_entries, &node_names);

    let smartctl_bin = find_smartctl(cfg.smartctl_override.as_deref());
    let mut records = Vec::with_capacity(disks_with_ids.len());

    for (disk, (id, weak)) in &disks_with_ids {
        let (is_root, mut mounts) = mount_map
            .get(&disk.node)
            .cloned()
            .unwrap_or_else(|| (false, Vec::new()));
        let mut more_mounts = None;
        if mounts.len() > MAX_MOUNTS {
            mounts.truncate(MAX_MOUNTS);
            more_mounts = Some(true);
        }

        let mut export_err: Option<Reason> = None;
        let export_path = cfg.smart_dir.join(format!("{}.json", disk.node));
        if let Some(res) = read_export_file(
            &export_path,
            SystemTime::now(),
            0,
            disk.model.as_deref(),
            disk.serial.as_deref(),
        ) {
            match res {
                Ok((mut smart, age))
                    if matches!(smart.state, DriveState::Ok | DriveState::Asleep) =>
                {
                    fill_ssd_hwmon_temp(
                        root,
                        &disk.node,
                        disk.kind,
                        smart.state,
                        &mut smart.metrics,
                    );
                    let display_model = smart
                        .model_name
                        .as_deref()
                        .or(disk.model.as_deref())
                        .and_then(sanitize_model);
                    let display_sn = smart
                        .serial_number
                        .as_deref()
                        .or(disk.serial.as_deref())
                        .and_then(sanitize_sn);
                    records.push((
                        DriveRecord {
                            v: 1,
                            g,
                            id: id.clone(),
                            node: disk.node.clone(),
                            model: display_model,
                            sn: display_sn,
                            bus: disk.bus,
                            kind: disk.kind,
                            cap: disk.cap,
                            state: smart.state,
                            reason: smart.reason,
                            src: Source::Export,
                            os: None,
                            flags: smart.flags,
                            weak: weak.then_some(true),
                            age,
                            root: is_root.then_some(true),
                            mounts,
                            more: more_mounts,
                            m: smart.metrics,
                        },
                        Instant::now(),
                    ));
                    continue;
                }
                Ok((smart, _)) => {
                    export_err = smart.reason;
                }
                Err(r) => {
                    export_err = Some(r);
                }
            }
        }

        // Source 2: direct smartctl.
        let mut direct_err: Option<Reason> = None;
        if let Some(bin) = &smartctl_bin {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                records.push((
                    DriveRecord {
                        v: 1,
                        g,
                        id: id.clone(),
                        node: disk.node.clone(),
                        model: disk.model.as_deref().and_then(sanitize_model),
                        sn: disk.serial.as_deref().and_then(sanitize_sn),
                        bus: disk.bus,
                        kind: disk.kind,
                        cap: disk.cap,
                        state: DriveState::Unavailable,
                        reason: Some(Reason::Timeout),
                        src: Source::Smartctl,
                        os: None,
                        flags: None,
                        weak: weak.then_some(true),
                        age: 0,
                        root: is_root.then_some(true),
                        mounts,
                        more: more_mounts,
                        m: None,
                    },
                    Instant::now(),
                ));
                continue;
            }
            let dev_arg = format!("/dev/{}", disk.node);
            let args: Vec<&str> = if disk.bus == Bus::Nvme {
                vec!["--json=c", "-x", &dev_arg]
            } else {
                vec!["--json=c", "-n", "standby", "-x", &dev_arg]
            };
            match run::run(bin, &args, remaining.min(CMD_TIMEOUT), MAX_STDOUT) {
                Ok(out) => {
                    let mut smart = smartctl::parse(&out.stdout);
                    if matches!(smart.state, DriveState::Ok | DriveState::Asleep) {
                        fill_ssd_hwmon_temp(
                            root,
                            &disk.node,
                            disk.kind,
                            smart.state,
                            &mut smart.metrics,
                        );
                        let display_model = smart
                            .model_name
                            .as_deref()
                            .or(disk.model.as_deref())
                            .and_then(sanitize_model);
                        let display_sn = smart
                            .serial_number
                            .as_deref()
                            .or(disk.serial.as_deref())
                            .and_then(sanitize_sn);
                        records.push((
                            DriveRecord {
                                v: 1,
                                g,
                                id: id.clone(),
                                node: disk.node.clone(),
                                model: display_model,
                                sn: display_sn,
                                bus: disk.bus,
                                kind: disk.kind,
                                cap: disk.cap,
                                state: smart.state,
                                reason: smart.reason,
                                src: Source::Smartctl,
                                os: None,
                                flags: smart.flags,
                                weak: weak.then_some(true),
                                age: 0,
                                root: is_root.then_some(true),
                                mounts,
                                more: more_mounts,
                                m: smart.metrics,
                            },
                            Instant::now(),
                        ));
                        continue;
                    }
                    direct_err = smart.reason;
                }
                Err(RunError::Timeout) => {
                    records.push((
                        DriveRecord {
                            v: 1,
                            g,
                            id: id.clone(),
                            node: disk.node.clone(),
                            model: disk.model.as_deref().and_then(sanitize_model),
                            sn: disk.serial.as_deref().and_then(sanitize_sn),
                            bus: disk.bus,
                            kind: disk.kind,
                            cap: disk.cap,
                            state: DriveState::Unavailable,
                            reason: Some(Reason::Timeout),
                            src: Source::Smartctl,
                            os: None,
                            flags: None,
                            weak: weak.then_some(true),
                            age: 0,
                            root: is_root.then_some(true),
                            mounts,
                            more: more_mounts,
                            m: None,
                        },
                        Instant::now(),
                    ));
                    continue;
                }
                Err(RunError::Spawn(_)) => {
                    direct_err = Some(Reason::ToolMissing);
                }
            }
        }

        // Source 3: sysfs fallback (inventory + hwmon temp for non-rotational only).
        let temp = read_hwmon_temp(root, &disk.node, disk.kind);
        let m = temp.map(|t| Metrics {
            temp: Some(t),
            ..Metrics::default()
        });
        let reason = export_err
            .or(direct_err)
            .unwrap_or(if smartctl_bin.is_none() {
                Reason::ToolMissing
            } else {
                Reason::Permission
            });

        records.push((
            DriveRecord {
                v: 1,
                g,
                id: id.clone(),
                node: disk.node.clone(),
                model: disk.model.as_deref().and_then(sanitize_model),
                sn: disk.serial.as_deref().and_then(sanitize_sn),
                bus: disk.bus,
                kind: disk.kind,
                cap: disk.cap,
                state: DriveState::Partial,
                reason: Some(reason),
                src: Source::Sysfs,
                os: None,
                flags: None,
                weak: weak.then_some(true),
                age: 0,
                root: is_root.then_some(true),
                mounts,
                more: more_mounts,
                m,
            },
            Instant::now(),
        ));
    }

    Ok((records, more_drives))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::time::Duration;
    use tempfile::TempDir;

    fn write_f(path: &Path, content: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn make_block(root: &Path, name: &str, removable: &str, size: &str, rotational: &str) {
        let base = root.join("sys/block").join(name);
        fs::create_dir_all(base.join("device")).unwrap();
        write_f(&base.join("removable"), removable.as_bytes());
        write_f(&base.join("size"), size.as_bytes());
        write_f(&base.join("queue/rotational"), rotational.as_bytes());
    }

    #[test]
    fn inventory_skips_removable_loop_dm_and_md() {
        let dir = TempDir::new().unwrap();
        make_block(dir.path(), "nvme0n1", "0", "2000409264", "0");
        make_block(dir.path(), "sda", "1", "120176640", "1");
        make_block(dir.path(), "loop0", "0", "102400", "0");
        make_block(dir.path(), "dm-0", "0", "102400", "0");
        make_block(dir.path(), "md0", "0", "102400", "1");
        make_block(dir.path(), "sr0", "0", "102400", "1");
        make_block(dir.path(), "sdb", "0", "0", "1");

        let disks = scan_sysfs(dir.path()).unwrap();
        assert_eq!(disks.len(), 1);
        assert_eq!(disks[0].node, "nvme0n1");
        assert_eq!(disks[0].bus, Bus::Nvme);
        assert_eq!(disks[0].kind, Kind::Ssd);
        assert_eq!(disks[0].cap, Some(2_000_409_264 * 512));
    }

    #[test]
    fn inventory_skips_emmc_boot_and_rpmb_hardware_areas() {
        let dir = TempDir::new().unwrap();
        make_block(dir.path(), "mmcblk0", "0", "61071360", "0");
        make_block(dir.path(), "mmcblk0boot0", "0", "8192", "0");
        make_block(dir.path(), "mmcblk0boot1", "0", "8192", "0");
        make_block(dir.path(), "mmcblk0rpmb", "0", "8192", "0");
        make_block(dir.path(), "mmcblk1", "0", "122142720", "0");
        make_block(dir.path(), "mmcblk1boot0", "0", "8192", "0");

        let disks = scan_sysfs(dir.path()).unwrap();
        let nodes: Vec<&str> = disks.iter().map(|d| d.node.as_str()).collect();
        assert_eq!(nodes, vec!["mmcblk0", "mmcblk1"]);
        assert_eq!(disks[0].bus, Bus::Mmc);
        assert_eq!(disks[0].kind, Kind::Ssd);
        assert_eq!(disks[0].cap, Some(61_071_360 * 512));
        assert_eq!(disks[1].bus, Bus::Mmc);
        assert_eq!(disks[1].kind, Kind::Ssd);
    }

    #[test]
    fn scan_sysfs_errors_on_corrupt_or_missing_required_attrs() {
        let dir = TempDir::new().unwrap();
        make_block(dir.path(), "sda", "0", "not-a-number", "1");
        assert!(scan_sysfs(dir.path()).is_err());

        // Missing size on a non-removable candidate disk.
        let dir2 = TempDir::new().unwrap();
        let base2 = dir2.path().join("sys/block/sda");
        fs::create_dir_all(base2.join("device")).unwrap();
        write_f(&base2.join("removable"), b"0\n");
        assert!(scan_sysfs(dir2.path()).is_err());

        // Corrupt removable attribute (not "0" or "1").
        let dir3 = TempDir::new().unwrap();
        make_block(dir3.path(), "sda", "corrupt", "1000", "1");
        assert!(scan_sysfs(dir3.path()).is_err());
    }

    #[test]
    fn identity_prefers_wwid_then_serial_then_weak() {
        let with_wwid = IdentityInput {
            node: "nvme0n1",
            wwid: Some("eui.0011223344556677"),
            model: Some("SSD"),
            serial: Some("SN1"),
            cap: Some(1_000_000),
        };
        let same_wwid_different_node = IdentityInput {
            node: "nvme1n1",
            wwid: Some("eui.0011223344556677"),
            model: Some("OTHER"),
            serial: Some("SN2"),
            cap: Some(2_000_000),
        };
        let a = assign_ids(&[with_wwid]);
        let b = assign_ids(&[same_wwid_different_node]);
        assert_eq!(a[0], b[0]);
        assert!(!a[0].1);

        let serial_only = IdentityInput {
            node: "sda",
            wwid: None,
            model: Some("HDD 8TB"),
            serial: Some("9XYZ001"),
            cap: Some(8_000_000),
        };
        let s = assign_ids(&[serial_only]);
        assert!(!s[0].1);

        let weak = IdentityInput {
            node: "vda",
            wwid: None,
            model: Some("VirtIO"),
            serial: None,
            cap: Some(50_000_000),
        };
        let w = assign_ids(&[weak]);
        assert!(w[0].1);
    }

    #[test]
    fn duplicate_ids_become_weak() {
        let d1 = IdentityInput {
            node: "sda",
            wwid: Some("dup-wwid"),
            model: Some("M"),
            serial: Some("S"),
            cap: Some(1000),
        };
        let d2 = IdentityInput {
            node: "sdb",
            wwid: Some("dup-wwid"),
            model: Some("M"),
            serial: Some("S"),
            cap: Some(1000),
        };
        let res = assign_ids(&[d1, d2]);
        assert!(res[0].1 && res[1].1);
        assert_ne!(res[0].0, res[1].0);
    }

    #[cfg(unix)]
    #[test]
    fn maps_partition_dm_and_md_to_whole_disks() {
        use std::os::unix::fs::symlink;
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        make_block(root, "nvme0n1", "0", "1000", "0");
        make_block(root, "sda", "0", "1000", "1");
        make_block(root, "sdb", "0", "1000", "1");

        write_f(&root.join("sys/block/nvme0n1/nvme0n1p1/partition"), b"1\n");
        fs::create_dir_all(root.join("sys/dev/block")).unwrap();
        symlink(
            root.join("sys/block/nvme0n1/nvme0n1p1"),
            root.join("sys/dev/block/259:1"),
        )
        .unwrap();

        write_f(&root.join("sys/block/sda/sda1/partition"), b"1\n");
        write_f(&root.join("sys/block/sdb/sdb1/partition"), b"1\n");
        fs::create_dir_all(root.join("sys/block/md0/slaves")).unwrap();
        symlink(
            root.join("sys/block/sda/sda1"),
            root.join("sys/block/md0/slaves/sda1"),
        )
        .unwrap();
        symlink(
            root.join("sys/block/sdb/sdb1"),
            root.join("sys/block/md0/slaves/sdb1"),
        )
        .unwrap();
        fs::create_dir_all(root.join("sys/block/dm-0/slaves")).unwrap();
        symlink(
            root.join("sys/block/md0"),
            root.join("sys/block/dm-0/slaves/md0"),
        )
        .unwrap();
        symlink(
            root.join("sys/block/dm-0"),
            root.join("sys/dev/block/253:0"),
        )
        .unwrap();

        let mountinfo = "\
22 1 259:1 / / rw,relatime - ext4 /dev/nvme0n1p1 rw
23 22 253:0 / /mnt/data\\040pool rw,relatime - ext4 /dev/mapper/vg-data rw
24 22 0:21 / /proc rw - proc proc rw
";
        let mounts = parse_mountinfo(mountinfo);
        let mapped = map_mounts(
            root,
            &mounts,
            &["nvme0n1".into(), "sda".into(), "sdb".into()],
        );
        assert_eq!(mapped["nvme0n1"], (true, vec![]));
        assert_eq!(mapped["sda"], (false, vec!["/mnt/data pool".into()]));
        assert_eq!(mapped["sdb"], (false, vec!["/mnt/data pool".into()]));
    }

    #[test]
    fn btrfs_mount_expands_to_all_members() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        make_block(root, "sda", "0", "1000", "1");
        make_block(root, "sdb", "0", "1000", "1");
        write_f(&root.join("sys/block/sda/sda1/partition"), b"1\n");
        write_f(&root.join("sys/block/sdb/sdb1/partition"), b"1\n");
        fs::create_dir_all(root.join("sys/fs/btrfs/uuid-1/devices/sda1")).unwrap();
        fs::create_dir_all(root.join("sys/fs/btrfs/uuid-1/devices/sdb1")).unwrap();

        let mountinfo = "30 1 0:42 / /mnt/legacy rw - btrfs /dev/sda1 rw\n";
        let mounts = parse_mountinfo(mountinfo);
        let mapped = map_mounts(root, &mounts, &["sda".into(), "sdb".into()]);
        assert_eq!(mapped["sda"], (false, vec!["/mnt/legacy".into()]));
        assert_eq!(mapped["sdb"], (false, vec!["/mnt/legacy".into()]));
    }

    #[cfg(unix)]
    #[test]
    fn root_and_boot_on_one_drive_link_once() {
        use std::os::unix::fs::symlink;
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        make_block(root, "nvme0n1", "0", "1000", "0");
        write_f(&root.join("sys/block/nvme0n1/nvme0n1p1/partition"), b"1\n");
        write_f(&root.join("sys/block/nvme0n1/nvme0n1p2/partition"), b"2\n");
        fs::create_dir_all(root.join("sys/dev/block")).unwrap();
        symlink(
            root.join("sys/block/nvme0n1/nvme0n1p1"),
            root.join("sys/dev/block/259:1"),
        )
        .unwrap();
        symlink(
            root.join("sys/block/nvme0n1/nvme0n1p2"),
            root.join("sys/dev/block/259:2"),
        )
        .unwrap();

        let mountinfo = "\
10 1 259:2 / / rw - ext4 /dev/nvme0n1p2 rw
11 10 259:1 / /boot rw - vfat /dev/nvme0n1p1 rw
12 10 259:1 / /boot rw - vfat /dev/nvme0n1p1 rw
";
        let mounts = parse_mountinfo(mountinfo);
        let mapped = map_mounts(root, &mounts, &["nvme0n1".into()]);
        assert_eq!(mapped["nvme0n1"], (true, vec!["/boot".into()]));
    }

    #[test]
    fn hwmon_is_read_only_for_non_rotational() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        write_f(
            &root.join("sys/block/nvme0n1/device/hwmon0/temp1_input"),
            b"44900\n",
        );
        write_f(
            &root.join("sys/block/sda/device/hwmon1/temp1_input"),
            b"36000\n",
        );

        assert_eq!(read_hwmon_temp(root, "nvme0n1", Kind::Ssd), Some(44.9));
        assert_eq!(read_hwmon_temp(root, "sda", Kind::Hdd), None);
        assert_eq!(read_hwmon_temp(root, "sda", Kind::Unknown), None);

        // Non-rotational SMART Ok missing temp falls back to hwmon; HDD and Asleep do not.
        let mut ssd_m = Some(Metrics {
            pass: Some(true),
            ..Metrics::default()
        });
        fill_ssd_hwmon_temp(root, "nvme0n1", Kind::Ssd, DriveState::Ok, &mut ssd_m);
        assert_eq!(ssd_m.as_ref().unwrap().temp, Some(44.9));

        let mut asleep_m = None;
        fill_ssd_hwmon_temp(
            root,
            "nvme0n1",
            Kind::Ssd,
            DriveState::Asleep,
            &mut asleep_m,
        );
        assert!(asleep_m.is_none());

        let mut hdd_m = Some(Metrics {
            pass: Some(true),
            ..Metrics::default()
        });
        fill_ssd_hwmon_temp(root, "sda", Kind::Hdd, DriveState::Ok, &mut hdd_m);
        assert_eq!(hdd_m.as_ref().unwrap().temp, None);
    }

    #[cfg(unix)]
    #[test]
    fn export_must_be_root_owned_fresh_and_matching() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
        const NVME_OK: &[u8] =
            include_bytes!("../../tests/fixtures/drive_health/smartctl_nvme_ok.json");

        let dir = TempDir::new().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let file = dir.path().join("nvme0n1.json");
        fs::write(&file, NVME_OK).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        let my_uid = fs::metadata(&file).unwrap().uid();
        let now = SystemTime::now();

        if my_uid != 0 {
            assert_eq!(
                read_export_file(
                    &file,
                    now,
                    0,
                    Some("Example SSD 1TB"),
                    Some("EXNVME00004B81")
                ),
                Some(Err(Reason::Permission))
            );
        }

        let ok = read_export_file(
            &file,
            now,
            my_uid,
            Some("Example SSD 1TB"),
            Some("EXNVME00004B81"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(ok.0.state, DriveState::Ok);
        assert!(ok.1 <= 5);

        fs::set_permissions(&file, fs::Permissions::from_mode(0o664)).unwrap();
        assert_eq!(
            read_export_file(&file, now, my_uid, Some("Example SSD 1TB"), None),
            Some(Err(Reason::Permission))
        );
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();

        let future_now = now + Duration::from_secs(901);
        assert_eq!(
            read_export_file(&file, future_now, my_uid, Some("Example SSD 1TB"), None),
            Some(Err(Reason::ExportStale))
        );

        // Replacement drive with different serial is ALWAYS rejected even when model matches.
        assert_eq!(
            read_export_file(
                &file,
                now,
                my_uid,
                Some("Example SSD 1TB"),
                Some("WRONG_SN")
            ),
            Some(Err(Reason::ExportMismatch))
        );
        // Without serial, an unrelated model is rejected.
        assert_eq!(
            read_export_file(&file, now, my_uid, Some("Wrong Model"), None),
            Some(Err(Reason::ExportMismatch))
        );

        let link = dir.path().join("link.json");
        symlink(&file, &link).unwrap();
        assert_eq!(
            read_export_file(&link, now, my_uid, Some("Example SSD 1TB"), None),
            Some(Err(Reason::Invalid))
        );
    }

    #[cfg(unix)]
    #[test]
    fn export_accepts_sata_16byte_truncated_and_sas_vendor_prefixed_models() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = TempDir::new().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();

        // Failing SATA drive with 18-char ATA model truncated to 16 bytes in sysfs.
        let sata_fail = br#"{"smartctl":{"exit_status":24},"model_name":"ST8000VN004-2M2101","serial_number":"WSD01234","smart_status":{"passed":false}}"#;
        let sata_path = dir.path().join("sda.json");
        fs::write(&sata_path, sata_fail).unwrap();
        fs::set_permissions(&sata_path, fs::Permissions::from_mode(0o644)).unwrap();
        let my_uid = fs::metadata(&sata_path).unwrap().uid();
        let now = SystemTime::now();

        // Matching serial decides directly even with truncated sysfs model.
        let res_serial = read_export_file(
            &sata_path,
            now,
            my_uid,
            Some("ST8000VN004-2M21"),
            Some("WSD01234"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(res_serial.0.state, DriveState::Ok);
        assert_eq!(res_serial.0.metrics.unwrap().pass, Some(false));

        // Without sysfs serial, 16-byte prefix truncation fallback still accepts it.
        let res_prefix = read_export_file(&sata_path, now, my_uid, Some("ST8000VN004-2M21"), None)
            .unwrap()
            .unwrap();
        assert_eq!(res_prefix.0.metrics.unwrap().pass, Some(false));

        // Replacement drive with different serial is still rejected!
        assert_eq!(
            read_export_file(
                &sata_path,
                now,
                my_uid,
                Some("ST8000VN004-2M21"),
                Some("WSD99999")
            ),
            Some(Err(Reason::ExportMismatch))
        );

        // SAS drive where smartctl reports "VENDOR PRODUCT" and sysfs reports "PRODUCT".
        let sas_ok = br#"{"smartctl":{"exit_status":0},"model_name":"SEAGATE ST8000NM0075","serial_number":"ZA100001","smart_status":{"passed":true}}"#;
        let sas_path = dir.path().join("sdb.json");
        fs::write(&sas_path, sas_ok).unwrap();
        fs::set_permissions(&sas_path, fs::Permissions::from_mode(0o644)).unwrap();
        let res_sas = read_export_file(&sas_path, now, my_uid, Some("ST8000NM0075"), None)
            .unwrap()
            .unwrap();
        assert_eq!(res_sas.0.metrics.unwrap().pass, Some(true));

        // Negative cases (Astra round 2 finding 3):
        // - Prefix shorter than 16 bytes (not libata truncation)
        assert!(!export_identity_matches(
            Some("SSD1000"),
            None,
            Some("SSD100"),
            None
        ));
        // - Suffix without whitespace vendor boundary
        assert!(!export_identity_matches(
            Some("OLDSSD"),
            None,
            Some("SSD"),
            None
        ));
        // - Conflicting models even with identical placeholder serials
        assert!(!export_identity_matches(
            Some("ABC"),
            Some("00000000"),
            Some("DEF"),
            Some("00000000")
        ));
        // - Valid 16-byte truncation where 16th byte is whitespace (trimmed to <16)
        assert!(export_identity_matches(
            Some("Example Drive   1TB"),
            None,
            Some("Example Drive"),
            None
        ));
    }

    proptest! {
        #[test]
        fn prop_parse_never_panics_on_arbitrary_bytes(bytes in prop::collection::vec(any::<u8>(), 0..=2048)) {
            let text = String::from_utf8_lossy(&bytes);
            let _ = parse_mountinfo(&text);
        }

        #[test]
        fn prop_ids_are_stable_under_reorder_and_rename(
            wwid1 in "[a-z0-9.]{6,20}",
            wwid2 in "[a-z0-9.]{6,20}",
            model1 in "[A-Za-z0-9][A-Za-z0-9 ]{1,14}[A-Za-z0-9]",
            serial1 in "[A-Za-z0-9]{5,16}",
            node1 in "[a-z]{3}[0-9]",
            node2 in "[a-z]{3}[0-9]",
        ) {
            prop_assume!(wwid1 != wwid2 && node1 != node2);
            let a = IdentityInput {
                node: &node1,
                wwid: Some(&wwid1),
                model: Some("M1"),
                serial: Some("S1"),
                cap: Some(1000),
            };
            let b = IdentityInput {
                node: &node2,
                wwid: None,
                model: Some(&model1),
                serial: Some(&serial1),
                cap: Some(2000),
            };
            let forward = assign_ids(&[a, b]);
            let a_renamed = IdentityInput { node: "nvme9n1", ..a };
            let b_renamed = IdentityInput { node: "sdz", ..b };
            let reversed = assign_ids(&[b_renamed, a_renamed]);
            prop_assert_eq!(&forward[0], &reversed[1]);
            prop_assert_eq!(&forward[1], &reversed[0]);
            prop_assert!(!forward[0].1 && !forward[1].1);
        }
    }
}
