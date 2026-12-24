use std::collections::HashMap;
use std::ffi::OsString;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::time::Instant;

use anyhow::Result;
use penatia_plugin_host_monitor::{KINDS, Report};
use sysinfo::{Networks, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System, UpdateKind};

type Counters = HashMap<String, [u64; 2]>;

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

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Only inspect executable and interpreter entry points. In particular a shell,
/// editor, MCP helper or search mentioning an agent is not itself an agent.
fn agent(name: &str, args: &[OsString]) -> Option<usize> {
    let kind = |name: &str| KINDS.iter().position(|&k| k == name);
    let mut argv = args.iter().map(|s| s.to_str().unwrap_or_default());
    let exe = argv.next().unwrap_or(name);
    if let Some(i) = kind(name).or_else(|| kind(basename(exe))) {
        return Some(i);
    }
    let runtime = basename(exe);
    if !matches!(
        runtime,
        "node" | "nodejs" | "bun" | "deno" | "python" | "python3"
    ) && !runtime.starts_with("python3.")
    {
        return None;
    }
    // Skip runtime flags, but never scan arbitrary options, prompts or inline code.
    let script = argv.find(|a| !a.starts_with("--") || matches!(*a, "--eval" | "--print"))?;
    if script == "-m" && argv.next() == Some("aider") {
        return kind("aider");
    }
    if script.starts_with('-') {
        return None;
    }
    let file = basename(script);
    let stem = file
        .strip_suffix(".js")
        .or_else(|| file.strip_suffix(".mjs"))
        .unwrap_or(file);
    if let Some(i) = kind(stem) {
        return Some(i);
    }
    for (marker, kind_name) in [
        ("/@anthropic-ai/claude-code/", "claude"),
        ("/@openai/codex/", "codex"),
        ("/@google/gemini-cli/", "gemini"),
        ("/.grok/", "grok"),
        ("/opencode-ai/", "opencode"),
    ] {
        if script.contains(marker) {
            return kind(kind_name);
        }
    }
    None
}

pub struct Collector {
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
            system,
            network,
            net_bytes,
            disk_bytes: disks(),
            previous: Instant::now(),
        }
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
        let fs = rustix::fs::statvfs("/")?;
        sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing()
                .without_tasks()
                .with_cmd(UpdateKind::OnlyIfNotSet),
        );
        let mut agents = [0; KINDS.len()];
        for p in sys.processes().values() {
            if p.status() != ProcessStatus::Zombie
                && let Some(i) = agent(p.name().to_str().unwrap_or_default(), p.cmd())
            {
                agents[i] += 1;
            }
        }
        Ok(Report {
            cpu: sys.global_cpu_usage().clamp(0.0, 100.0),
            load: [load.one, load.five, load.fifteen],
            memory: [sys.used_memory(), sys.total_memory()],
            swap: [sys.used_swap(), sys.total_swap()],
            root: [fs.f_bavail * fs.f_frsize, fs.f_blocks * fs.f_frsize],
            network,
            disk,
            agents,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_entry_points_only() {
        let classify = |name: &str, args: &[&str]| {
            agent(name, &args.iter().map(OsString::from).collect::<Vec<_>>()).map(|i| KINDS[i])
        };
        for kind in KINDS {
            assert_eq!(classify(kind, &[]), Some(kind));
        }
        assert_eq!(
            classify(
                "node",
                &["node", "--flag", "/path/@google/gemini-cli/dist/index.js"]
            ),
            Some("gemini")
        );
        assert_eq!(
            classify("python", &["python", "-m", "aider"]),
            Some("aider")
        );
        assert_eq!(
            classify("node", &["node", "/bin/codex.js", "claude"]),
            Some("codex")
        );
        assert_eq!(classify("codex-code-mode-host", &[]), None);
        assert_eq!(classify("Claude", &["/Applications/Claude"]), None);
        assert_eq!(classify("zsh", &["zsh", "-c", "codex"]), None);
        assert_eq!(classify("node", &["node", "helper.js", "codex"]), None);
        assert_eq!(classify("node", &["node", "-e", "claude"]), None);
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
