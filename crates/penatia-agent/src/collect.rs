use std::collections::HashMap;
use std::num::NonZeroU32;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::time::Instant;

use anyhow::Result;
use penatia_plugin_host_monitor::Report;
use sysinfo::{Networks, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

type Counters = HashMap<String, [u64; 2]>;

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
        .filter(|(name, _)| !matches!(name.as_str(), "lo" | "lo0"))
        .map(|(name, data)| {
            (
                name.clone(),
                [data.total_received(), data.total_transmitted()],
            )
        })
        .collect()
}

impl Collector {
    pub fn new() -> Self {
        let mut system = System::new();
        system.refresh_cpu_usage();
        let mut network = Networks::new();
        let net_bytes = network_bytes(&mut network);
        Self {
            #[cfg(windows)]
            volumes: Default::default(),
            cpu_model: system.cpus().first().and_then(|cpu| identity(cpu.brand())),
            os_version: System::long_os_version().as_deref().and_then(identity),
            system,
            network,
            net_bytes,
            disk_bytes: disks(),
            previous: Instant::now(),
        }
    }

    pub fn host_json(&mut self) -> Result<String> {
        let report = self.sample()?;
        #[cfg(windows)]
        return crate::windows::encode(&report, &self.volumes);
        #[cfg(unix)]
        Ok(serde_json::to_string(&report)?)
    }

    pub fn sample(&mut self) -> Result<Report> {
        let elapsed = self.previous.elapsed().as_secs_f64();
        self.previous = Instant::now();
        let sys = &mut self.system;
        sys.refresh_cpu_usage();
        sys.refresh_memory();
        let load = System::load_average();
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
        let mut collector = Collector::new();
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
            network: [u64::MAX; 2],
            disk: Some([u64::MAX; 2]),
            agents: [u32::MAX; 8],
        };
        assert!(serde_json::to_vec(&report).unwrap().len() + 66 <= penatia_wire::MAX_LINE);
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
        assert_eq!(ioreg(mac)["0x123"], [23, 500]);
    }

    #[test]
    fn ignores_resets_and_new_interfaces() {
        let old = Counters::from([("eth0".into(), [400, 22]), ("gone".into(), [1, 23])]);
        let new = Counters::from([("eth0".into(), [200, 222]), ("new".into(), [4000, 50])]);
        assert_eq!(rates(&old, &new, 2.5), [0, 80]);
    }
}
