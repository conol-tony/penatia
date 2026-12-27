use std::collections::HashMap;
use std::ffi::OsString;
use std::num::NonZeroU32;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::time::Instant;

use anyhow::Result;
use penatia_plugin_host_monitor::Report;
#[cfg(any(unix, test))]
use penatia_plugin_host_monitor::{MAX_VOLUMES, Volume};
use sysinfo::{Networks, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

type Counters = HashMap<OsString, [u64; 2]>;

#[cfg(windows)]
fn disks() -> Option<Counters> {
    None
}

/// Difference each interface/drive separately. A newly attached device has no
/// baseline, and removing one must not cancel traffic on the others.
fn rates(before: &Counters, after: &Counters, seconds: f64) -> [u64; 2] {
    std::array::from_fn(|i| {
        let bytes: f64 = after
            .iter()
            .filter_map(|(name, current)| {
                Some(current[i].saturating_sub(before.get(name)?[i]) as f64)
            })
            .sum();
        (bytes / seconds).round() as u64
    })
}

#[cfg(any(target_os = "linux", test))]
fn diskstats(text: &str, whole_disk: impl Fn(&str) -> bool) -> Counters {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let name = fields.nth(2)?;
            // /proc/diskstats always uses 512-byte sectors, even on 4K drives.
            let read = fields.nth(2)?.parse::<u64>().ok()?.checked_mul(512)?;
            let written = fields.nth(3)?.parse::<u64>().ok()?.checked_mul(512)?;
            whole_disk(name).then(|| (name.into(), [read, written]))
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn disks() -> Option<Counters> {
    let text = std::fs::read_to_string("/proc/diskstats").ok()?;
    // Skip partitions, loop devices and virtual stacks (md, dm) over the same drives.
    let counters = diskstats(&text, |name| {
        Path::new("/sys/block").join(name).join("device").exists()
    });
    (!counters.is_empty()).then_some(counters)
}

#[cfg(any(target_os = "macos", test))]
fn ioreg(text: &str) -> Counters {
    let mut result = Counters::new();
    let mut id = None;
    for line in text.lines() {
        if let Some((_, rest)) = line.split_once("<class ") {
            id = rest
                .split_once(", id ")
                .and_then(|(_, s)| s.split_once(','))
                .map(|(id, _)| id);
        } else if line.contains("\"Statistics\" = ")
            && let Some(name) = id.take()
        {
            let counter = |key: &str| {
                line.split_once(key)?
                    .1
                    .split([',', '}'])
                    .next()?
                    .parse()
                    .ok()
            };
            if let (Some(read), Some(written)) =
                (counter("\"Bytes (Read)\"="), counter("\"Bytes (Write)\"="))
            {
                result.insert(name.into(), [read, written]);
            }
        }
    }
    result
}

#[cfg(target_os = "macos")]
fn disks() -> Option<Counters> {
    // Count each storage driver once, even when many APFS volumes share it.
    let output = std::process::Command::new("/usr/sbin/ioreg")
        .args(["-rc", "IOBlockStorageDriver", "-d1", "-w0"])
        .output()
        .ok()?;
    let counters = ioreg(&String::from_utf8_lossy(&output.stdout));
    (output.status.success() && !counters.is_empty()).then_some(counters)
}

// Root is sampled separately, even in a container without a block-backed /.
#[cfg(any(target_os = "linux", test))]
fn linux_mounts(info: &str) -> Vec<String> {
    let mut devices = HashMap::new();
    for line in info.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let mut fields = left.split_ascii_whitespace().skip(2);
        let (Some(dev), Some(root), Some(path)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let mut fs = right.split_ascii_whitespace();
        let (Some(kind), Some(source)) = (fs.next(), fs.next()) else {
            continue;
        };
        // Btrfs has an anonymous major:minor, but its source is still a block device.
        if !source.starts_with("/dev/")
            || kind.starts_with("fuse")
            || kind.starts_with("cgroup")
            || matches!(
                kind,
                "proc"
                    | "sysfs"
                    | "tmpfs"
                    | "devtmpfs"
                    | "overlay"
                    | "squashfs"
                    | "autofs"
                    | "binfmt_misc"
                    | "nsfs"
                    | "debugfs"
                    | "tracefs"
                    | "pstore"
                    | "efivarfs"
            )
        {
            continue;
        }
        let path = path
            .replace(r"\040", " ")
            .replace(r"\011", "\t")
            .replace(r"\012", "\n")
            .replace(r"\134", "\\");
        // Prefer the actual filesystem root to a bind of a subdirectory.
        let candidate = (path != "/", root != "/", path.len(), path);
        let entry = devices
            .entry(if kind == "btrfs" { source } else { dev })
            .or_insert_with(|| candidate.clone());
        if candidate < *entry {
            *entry = candidate;
        }
    }
    devices.into_values().map(|(_, _, _, path)| path).collect()
}

#[cfg(target_os = "linux")]
fn mounts() -> Vec<String> {
    let info = std::fs::read("/proc/self/mountinfo").unwrap_or_default();
    linux_mounts(&String::from_utf8_lossy(&info))
}

#[cfg(any(target_os = "macos", test))]
fn mac_mounts(entries: &[(String, String, String, bool)]) -> Vec<String> {
    // /dev/disk3s1s1 (sealed snapshot) and /dev/disk3s5 share disk3.
    fn container(source: &str) -> Option<&str> {
        Some(source.strip_prefix("/dev/disk")?.split_once('s')?.0)
    }
    let boot = entries
        .iter()
        .find(|(path, _, kind, _)| path == "/" && kind == "apfs")
        .and_then(|(_, source, _, _)| container(source));
    entries
        .iter()
        .filter(|(path, source, kind, hidden)| {
            source.starts_with("/dev/disk")
                && !matches!(kind.as_str(), "autofs" | "devfs")
                // Apple also mounts simulator runtimes, cryptexes and
                // auxiliary partitions as hidden local disks.
                && (!hidden || (path.starts_with("/Volumes/") && container(source) != boot))
                && !(path.starts_with("/System/Volumes/")
                    && kind == "apfs"
                    && boot.is_some()
                    && container(source) == boot)
        })
        .map(|(path, _, _, _)| path.clone())
        .collect()
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn mounts() -> Vec<String> {
    fn field(bytes: &[libc::c_char]) -> String {
        String::from_utf8_lossy(
            &bytes
                .iter()
                .take_while(|&&b| b != 0)
                .map(|&b| b as u8)
                .collect::<Vec<_>>(),
        )
        .into_owned()
    }
    // SAFETY: the first call queries the count. The second writes at most
    // capacity initialized statfs records to caller-owned storage.
    let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    if count <= 0 {
        return vec![];
    }
    let mut list = Vec::<libc::statfs>::with_capacity(count as usize + 4);
    let bytes = list.capacity() * std::mem::size_of::<libc::statfs>();
    let n = unsafe { libc::getfsstat(list.as_mut_ptr(), bytes as _, libc::MNT_NOWAIT) };
    if n <= 0 || n as usize > list.capacity() {
        return vec![];
    }
    unsafe { list.set_len(n as usize) };
    mac_mounts(
        &list
            .iter()
            .map(|fs| {
                (
                    field(&fs.f_mntonname),
                    field(&fs.f_mntfromname),
                    field(&fs.f_fstypename),
                    fs.f_flags & libc::MNT_DONTBROWSE as u32 != 0,
                )
            })
            .collect::<Vec<_>>(),
    )
}

#[cfg(unix)]
fn volumes(mut paths: Vec<String>) -> Vec<Volume> {
    paths.sort();
    paths.dedup();
    paths
        .into_iter()
        .filter(|path| path.starts_with('/') && path != "/" && !path.contains(char::is_control))
        .filter_map(|mount| {
            let fs = rustix::fs::statvfs(mount.as_str()).ok()?;
            let free = fs.f_bavail.checked_mul(fs.f_frsize)?;
            let total = fs.f_blocks.checked_mul(fs.f_frsize)?;
            (free > 0 && free <= total).then_some(Volume { mount, free, total })
        })
        .take(MAX_VOLUMES)
        .collect()
}

// Bound even JSON-escaped identity strings within the P1 line budget.
fn identity(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty() && value.len() <= 80 && !value.contains(char::is_control))
        .then(|| value.to_owned())
}

pub struct Collector {
    #[cfg(windows)]
    volumes: crate::windows::Volumes,
    cpu_model: Option<String>,
    os_version: Option<String>,
    system: System,
    network: Networks,
    previous: Instant,
    net_bytes: Counters,
    disk_bytes: Option<Counters>,
}

fn network_bytes(network: &mut Networks) -> Counters {
    network.refresh(true);
    network
        .iter()
        .filter(|(name, _)| !matches!(name.to_str(), Some("lo" | "lo0")))
        .map(|(name, data)| {
            (
                name.clone(),
                [data.total_received(), data.total_transmitted()],
            )
        })
        .collect()
}

impl Collector {
    pub fn new() -> Result<Self> {
        let mut system = System::new()?;
        system.refresh_cpu_usage();
        let mut network = Networks::new()?;
        let net_bytes = network_bytes(&mut network);
        Ok(Self {
            #[cfg(windows)]
            volumes: Default::default(),
            cpu_model: system.cpus().first().and_then(|cpu| identity(cpu.brand())),
            os_version: System::long_os_version().ok().as_deref().and_then(identity),
            system,
            network,
            net_bytes,
            disk_bytes: disks(),
            previous: Instant::now(),
        })
    }

    pub fn host_json(&mut self) -> Result<String> {
        let report = self.sample()?;
        #[cfg(windows)]
        return crate::windows::encode(&report, &self.volumes);
        #[cfg(unix)]
        crate::protocol::encode_host(report)
    }

    pub fn sample(&mut self) -> Result<Report> {
        let elapsed = self.previous.elapsed().as_secs_f64();
        self.previous = Instant::now();
        let sys = &mut self.system;
        sys.refresh_cpu_usage();
        sys.refresh_memory();
        // Windows returns Err(Unsupported) in sysinfo 0.40; fall back to zeros to preserve the 3-number report schema.
        let load = System::load_average().unwrap_or_default();
        let net = network_bytes(&mut self.network);
        let network = rates(&self.net_bytes, &net, elapsed);
        self.net_bytes = net;
        let io = disks();
        let disk = self
            .disk_bytes
            .as_ref()
            .zip(io.as_ref())
            .map(|(a, b)| rates(a, b, elapsed));
        self.disk_bytes = io;
        #[cfg(unix)]
        let fs = rustix::fs::statvfs("/")?;
        #[cfg(windows)]
        let root = crate::windows::refresh(&mut self.volumes)?;
        sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing()
                .without_tasks()
                .with_cmd(UpdateKind::Always),
        );
        Ok(Report {
            cpu: sys.global_cpu_usage().clamp(0.0, 100.0),
            cpu_count: NonZeroU32::new(u32::try_from(sys.cpus().len())?),
            cpu_model: self.cpu_model.clone(),
            os_version: self.os_version.clone(),
            load: [load.one, load.five, load.fifteen],
            memory: [sys.used_memory(), sys.total_memory()],
            swap: [sys.used_swap(), sys.total_swap()],
            #[cfg(unix)]
            root: [fs.f_bavail * fs.f_frsize, fs.f_blocks * fs.f_frsize],
            #[cfg(unix)]
            volumes: volumes(mounts()),
            #[cfg(windows)]
            volumes: Vec::new(),
            #[cfg(windows)]
            root,
            network,
            disk,
            agents: crate::agents::counts(sys.processes()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_logical_cpus_on_every_sample() {
        let mut collector = Collector::new().unwrap();
        let logical = collector.system.cpus().len();
        assert!(logical > 0);
        for _ in 0..2 {
            let sample = collector.sample().unwrap();
            let wire = serde_json::to_vec(&sample).unwrap();
            let report = Report::parse(&wire).unwrap();
            assert_eq!(report.cpu_count.unwrap().get() as usize, logical);
            assert_eq!(report.cpu_model, collector.cpu_model);
            assert_eq!(report.os_version, collector.os_version);
        }
    }

    #[test]
    fn identity_fits_signed_report_even_with_json_escaping() {
        assert_eq!(identity("  "), None);
        assert_eq!(identity(&"x".repeat(81)), None);
        assert_eq!(identity("line\nbreak"), None);
        let report = Report {
            cpu: 100.0,
            cpu_count: NonZeroU32::new(u32::MAX),
            cpu_model: identity(&"\"".repeat(80)),
            os_version: identity(&"\\".repeat(80)),
            load: [f64::MAX; 3],
            memory: [u64::MAX; 2],
            swap: [u64::MAX; 2],
            root: [u64::MAX; 2],
            volumes: (0..MAX_VOLUMES)
                .map(|i| Volume {
                    mount: format!("/{i}{}", "\"\\".repeat(200)),
                    free: u64::MAX,
                    total: u64::MAX,
                })
                .collect(),
            network: [u64::MAX; 2],
            disk: Some([u64::MAX; 2]),
            agents: [u32::MAX; 8],
        };
        let wire = crate::protocol::encode_host(report).unwrap();
        assert!(wire.len() + 66 <= penatia_wire::MAX_LINE);
        assert!(Report::parse(wire.as_bytes()).unwrap().volumes.is_empty());
    }

    #[test]
    fn linux_keeps_array_and_discards_binds_and_pseudo_mounts() {
        let mut paths = linux_mounts(
            r"1 0 8:1 / / rw - ext4 /dev/sda1 rw
2 1 0:34 /folder /a rw - btrfs /dev/md100 rw
3 1 0:34 / /data rw shared:1 - btrfs /dev/md100 rw
4 1 8:1 /etc /bind rw - ext4 /dev/sda1 rw
5 1 8:2 / /My\040Disk rw - ext4 /dev/sda2 rw
6 1 0:1 / /tmp rw - tmpfs tmpfs rw
7 1 7:1 / /snap rw - squashfs /dev/loop0 ro
8 1 0:2 / /fuse rw - fuse.sshfs /dev/fuse rw",
        );
        paths.sort();
        assert_eq!(paths, ["/", "/My Disk", "/data"]);
    }

    #[test]
    fn mac_skips_boot_helpers_but_keeps_external_volumes() {
        let entries = [
            ("/", "/dev/disk3s1s1", "apfs"),
            ("/System/Volumes/Data", "/dev/disk3s5", "apfs"),
            ("/Volumes/Backup", "/dev/disk4s1", "apfs"),
            ("/Volumes/Recovery", "/dev/disk3s3", "apfs"),
            ("/System/Volumes/Hardware", "/dev/disk1s1", "apfs"),
            ("/Library/Developer/Simulator", "/dev/disk5s1", "apfs"),
            ("/dev", "devfs", "devfs"),
            ("/home", "map auto_home", "autofs"),
        ]
        .map(|(a, b, c)| {
            (
                a.into(),
                b.into(),
                c.into(),
                !matches!(a, "/" | "/System/Volumes/Data"),
            )
        });
        assert_eq!(mac_mounts(&entries), ["/", "/Volumes/Backup"]);
    }

    #[test]
    fn parses_drive_counters_once() {
        let linux = "8 0 sda 1 0 22 0 1 2 31 3 0 0 0\n8 1 sda1 2 0 22 1 3 0 30 1";
        assert_eq!(
            diskstats(linux, |s| s == "sda"),
            Counters::from([("sda".into(), [11264, 15872])])
        );
        let mac = r#"+-o IOBlockStorageDriver  <class IOBlockStorageDriver, id 0x123, registered>
        "Statistics" = {"Bytes (Write)"=500,"Bytes (Read)"=23}"#;
        assert_eq!(ioreg(mac)[std::ffi::OsStr::new("0x123")], [23, 500]);
    }

    #[test]
    fn zero_load_fallback_produces_valid_report() {
        let load = sysinfo::LoadAvg::default();
        let report = Report {
            load: [load.one, load.five, load.fifteen],
            memory: [1, 2],
            root: [1, 2],
            ..Default::default()
        };
        assert_eq!(report.load, [0.0, 0.0, 0.0]);
        let wire = crate::protocol::encode_host(report).unwrap();
        assert_eq!(
            Report::parse(wire.as_bytes()).unwrap().load,
            [0.0, 0.0, 0.0]
        );
    }

    #[test]
    fn ignores_resets_and_new_interfaces() {
        let old = Counters::from([("eth0".into(), [400, 22]), ("gone".into(), [1, 23])]);
        let new = Counters::from([("eth0".into(), [200, 222]), ("new".into(), [4000, 50])]);
        assert_eq!(rates(&old, &new, 2.5), [0, 80]);
    }
}
