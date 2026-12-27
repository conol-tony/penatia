//! macOS drive health parsers (`system_profiler`, `diskutil` plist-as-JSON) and live sweep.

#[cfg(target_os = "macos")]
use std::collections::{BTreeSet, HashMap};
#[cfg(target_os = "macos")]
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::time::Instant;

use penatia_plugin_host_monitor::drive::{
    Bus, DriveRecord, DriveState, Kind, MAX_SAFE_INT, OsVerdict, Reason, Source, is_valid_node,
    sanitize_model, sanitize_sn,
};
use serde_json::Value;

use super::smartctl::SmartRead;
use super::{IdentityInput, assign_ids};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MacDisk {
    pub bsd_name: String,
    pub model: Option<String>,
    pub serial: Option<String>,
    pub cap: Option<u64>,
    pub bus: Bus,
    pub kind: Kind,
    pub os_verdict: Option<OsVerdict>,
}

fn parse_os_verdict(raw: Option<&str>) -> Option<OsVerdict> {
    match raw.map(str::trim) {
        Some("Verified") => Some(OsVerdict::Verified),
        Some("Failing") => Some(OsVerdict::Failing),
        _ => None,
    }
}

fn collect_items(val: &Value, bus: Bus, out: &mut Vec<MacDisk>) {
    match val {
        Value::Array(arr) => {
            for item in arr {
                collect_items(item, bus, out);
            }
        }
        Value::Object(obj) => {
            if let Some(bsd) = obj
                .get("bsd_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| is_valid_node(s))
            {
                let model = obj
                    .get("device_model")
                    .or_else(|| obj.get("_name"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let serial = obj
                    .get("device_serial")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let cap = obj
                    .get("size_in_bytes")
                    .and_then(Value::as_u64)
                    .filter(|&c| c > 0 && c <= MAX_SAFE_INT);
                let kind = if bus == Bus::Nvme {
                    Kind::Ssd
                } else {
                    match obj
                        .get("spsata_medium_type")
                        .and_then(Value::as_str)
                        .map(|s| s.to_ascii_lowercase())
                        .as_deref()
                    {
                        Some(s) if s.contains("solid state") => Kind::Ssd,
                        Some(s) if s.contains("rotational") => Kind::Hdd,
                        _ => Kind::Unknown,
                    }
                };
                let os_verdict = parse_os_verdict(obj.get("smart_status").and_then(Value::as_str));
                out.push(MacDisk {
                    bsd_name: bsd.to_owned(),
                    model,
                    serial,
                    cap,
                    bus,
                    kind,
                    os_verdict,
                });
            }
            if let Some(items) = obj.get("_items") {
                collect_items(items, bus, out);
            }
        }
        _ => {}
    }
}

/// Parse `system_profiler -json SPNVMeDataType SPSerialATADataType`.
pub fn parse_system_profiler(json: &[u8]) -> Vec<MacDisk> {
    let Ok(root) = serde_json::from_slice::<Value>(json) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(nvme) = root.get("SPNVMeDataType") {
        collect_items(nvme, Bus::Nvme, &mut out);
    }
    if let Some(sata) = root.get("SPSerialATADataType") {
        collect_items(sata, Bus::Sata, &mut out);
    }
    out.sort_by(|a, b| a.bsd_name.cmp(&b.bsd_name));
    out.dedup_by(|a, b| a.bsd_name == b.bsd_name);
    out
}

/// Strip APFS/partition slice suffixes (`disk0s2` or `disk0s2s1` -> `disk0`).
pub fn whole_disk_name(dev: &str) -> Option<String> {
    let name = dev.trim().strip_prefix("/dev/").unwrap_or(dev.trim());
    let rest = name.strip_prefix("disk")?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    Some(format!("disk{digits}"))
}

/// Parse `diskutil info -plist <path> | plutil -convert json -o - -` output into
/// physical whole-disk BSD names (`disk0`, ...).
pub fn parse_diskutil_json(json: &[u8]) -> Vec<String> {
    let Ok(root) = serde_json::from_slice::<Value>(json) else {
        return Vec::new();
    };
    let mut disks = Vec::new();
    if let Some(stores) = root.get("APFSPhysicalStores").and_then(Value::as_array) {
        for store in stores {
            if let Some(name) = store
                .get("APFSPhysicalStore")
                .and_then(Value::as_str)
                .and_then(whole_disk_name)
                && !disks.contains(&name)
            {
                disks.push(name);
            }
        }
    }
    if disks.is_empty()
        && let Some(parent) = root
            .get("ParentWholeDisk")
            .and_then(Value::as_str)
            .and_then(whole_disk_name)
    {
        disks.push(parent);
    }
    disks
}

/// Build wire `DriveRecord`s from parsed macOS inventory, mount map, and optional smartctl reads.
pub fn build_records(
    g: u32,
    disks: &[MacDisk],
    mounts_by_disk: &std::collections::HashMap<String, (bool, Vec<String>)>,
    smart_by_disk: &std::collections::HashMap<String, Result<SmartRead, Reason>>,
) -> Vec<DriveRecord> {
    let id_inputs: Vec<IdentityInput<'_>> = disks
        .iter()
        .map(|d| IdentityInput {
            node: &d.bsd_name,
            wwid: None,
            model: d.model.as_deref(),
            serial: d.serial.as_deref(),
            cap: d.cap,
        })
        .collect();
    let ids = assign_ids(&id_inputs);

    disks
        .iter()
        .zip(ids)
        .map(|(disk, (id, weak))| {
            let (is_root, mounts) = mounts_by_disk
                .get(&disk.bsd_name)
                .cloned()
                .unwrap_or_else(|| (false, Vec::new()));

            match smart_by_disk.get(&disk.bsd_name) {
                Some(Ok(smart)) if matches!(smart.state, DriveState::Ok | DriveState::Asleep) => {
                    DriveRecord {
                        v: 1,
                        g,
                        id,
                        node: disk.bsd_name.clone(),
                        model: disk.model.as_deref().and_then(sanitize_model),
                        sn: disk.serial.as_deref().and_then(sanitize_sn),
                        bus: disk.bus,
                        kind: disk.kind,
                        cap: disk.cap,
                        state: smart.state,
                        reason: smart.reason,
                        src: Source::Smartctl,
                        os: disk.os_verdict,
                        flags: smart.flags,
                        weak: weak.then_some(true),
                        age: 0,
                        root: is_root.then_some(true),
                        mounts,
                        more: None,
                        m: smart.metrics.clone(),
                    }
                }
                other => {
                    let reason = match other {
                        Some(Ok(smart)) => smart.reason.unwrap_or(Reason::Unsupported),
                        Some(Err(r)) => *r,
                        None => Reason::ToolMissing,
                    };
                    DriveRecord {
                        v: 1,
                        g,
                        id,
                        node: disk.bsd_name.clone(),
                        model: disk.model.as_deref().and_then(sanitize_model),
                        sn: disk.serial.as_deref().and_then(sanitize_sn),
                        bus: disk.bus,
                        kind: disk.kind,
                        cap: disk.cap,
                        state: DriveState::Partial,
                        reason: Some(reason),
                        src: Source::Diskutil,
                        os: disk.os_verdict,
                        flags: None,
                        weak: weak.then_some(true),
                        age: 0,
                        root: is_root.then_some(true),
                        mounts,
                        more: None,
                        m: None,
                    }
                }
            }
        })
        .collect()
}

#[cfg(target_os = "macos")]
fn find_smartctl(override_path: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = override_path {
        return (p.is_absolute() && p.is_file()).then(|| p.to_path_buf());
    }
    for candidate in [
        "/opt/homebrew/sbin/smartctl",
        "/opt/homebrew/bin/smartctl",
        "/usr/local/sbin/smartctl",
    ] {
        let p = Path::new(candidate);
        if p.is_file() {
            return Some(p.to_path_buf());
        }
    }
    None
}

#[cfg(target_os = "macos")]
pub fn sweep(
    g: u32,
    cfg: &super::Config,
    deadline: Instant,
) -> Result<(Vec<DriveRecord>, bool), Reason> {
    use super::run::{self, CMD_TIMEOUT, MAX_STDOUT, RunError};
    use super::smartctl;
    use penatia_plugin_host_monitor::drive::{MAX_DRIVES_PER_SWEEP, MAX_MOUNTS, is_valid_mount};

    let remaining = deadline.saturating_duration_since(Instant::now());
    let sp = run::run(
        Path::new("/usr/sbin/system_profiler"),
        &["-json", "SPNVMeDataType", "SPSerialATADataType"],
        remaining.min(CMD_TIMEOUT),
        MAX_STDOUT,
    )
    .map_err(|e| match e {
        RunError::Timeout => Reason::Timeout,
        RunError::Spawn(_) => Reason::ToolMissing,
    })?;
    let all_disks = parse_system_profiler(&sp.stdout);
    let more = all_disks.len() > usize::from(MAX_DRIVES_PER_SWEEP);
    let disks: Vec<MacDisk> = all_disks
        .into_iter()
        .take(usize::from(MAX_DRIVES_PER_SWEEP))
        .collect();

    let mut mount_paths = vec!["/".to_owned()];
    if let Ok(entries) = std::fs::read_dir("/Volumes") {
        let mut vols: Vec<String> = entries
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                p.is_dir().then(|| p.to_string_lossy().into_owned())
            })
            .collect();
        vols.sort();
        mount_paths.extend(vols.into_iter().take(MAX_MOUNTS));
    }

    let mut mounts_map: HashMap<String, (bool, BTreeSet<String>)> = HashMap::new();
    for mp in mount_paths {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        let Ok(plist) = run::run(
            Path::new("/usr/sbin/diskutil"),
            &["info", "-plist", &mp],
            rem.min(CMD_TIMEOUT),
            MAX_STDOUT,
        ) else {
            continue;
        };
        if !plist.status.success() {
            continue;
        }
        let rem2 = deadline.saturating_duration_since(Instant::now());
        let Ok(json) = run::run_with_stdin(
            Path::new("/usr/bin/plutil"),
            &["-convert", "json", "-o", "-", "-"],
            Some(&plist.stdout),
            rem2.min(CMD_TIMEOUT),
            MAX_STDOUT,
        ) else {
            continue;
        };
        if !json.status.success() {
            continue;
        }
        for disk_name in parse_diskutil_json(&json.stdout) {
            let slot = mounts_map
                .entry(disk_name)
                .or_insert_with(|| (false, BTreeSet::new()));
            if mp == "/" {
                slot.0 = true;
            } else if is_valid_mount(&mp) {
                slot.1.insert(mp.clone());
            }
        }
    }
    let mounts_by_disk: HashMap<String, (bool, Vec<String>)> = mounts_map
        .into_iter()
        .map(|(k, (r, s))| (k, (r, s.into_iter().take(MAX_MOUNTS).collect())))
        .collect();

    let mut smart_by_disk = HashMap::new();
    if let Some(bin) = find_smartctl(cfg.smartctl_override.as_deref()) {
        for disk in &disks {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                smart_by_disk.insert(disk.bsd_name.clone(), Err(Reason::Timeout));
                continue;
            }
            match run::run(
                &bin,
                &["--json=c", "-x", &disk.bsd_name],
                rem.min(CMD_TIMEOUT),
                MAX_STDOUT,
            ) {
                Ok(out) => {
                    smart_by_disk.insert(disk.bsd_name.clone(), Ok(smartctl::parse(&out.stdout)));
                }
                Err(RunError::Timeout) => {
                    smart_by_disk.insert(disk.bsd_name.clone(), Err(Reason::Timeout));
                }
                Err(RunError::Spawn(_)) => {
                    smart_by_disk.insert(disk.bsd_name.clone(), Err(Reason::ToolMissing));
                }
            }
        }
    }

    Ok((
        build_records(g, &disks, &mounts_by_disk, &smart_by_disk),
        more,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const SP_FIXTURE: &[u8] =
        include_bytes!("../../tests/fixtures/drive_health/macos_system_profiler.json");
    const DU_FIXTURE: &[u8] =
        include_bytes!("../../tests/fixtures/drive_health/macos_diskutil_root.json");

    #[test]
    fn apfs_root_maps_to_physical_store() {
        assert_eq!(parse_diskutil_json(DU_FIXTURE), vec!["disk0"]);
        assert_eq!(whole_disk_name("disk3s1s1").as_deref(), Some("disk3"));
        assert_eq!(whole_disk_name("/dev/disk0s2").as_deref(), Some("disk0"));
    }

    #[test]
    fn verified_maps_to_os_only() {
        let disks = parse_system_profiler(SP_FIXTURE);
        assert_eq!(disks.len(), 1);
        assert_eq!(disks[0].bsd_name, "disk0");
        assert_eq!(disks[0].os_verdict, Some(OsVerdict::Verified));

        let mut mounts = HashMap::new();
        mounts.insert("disk0".into(), (true, vec![]));
        let records = build_records(1, &disks, &mounts, &HashMap::new());
        assert_eq!(records.len(), 1);
        let r = &records[0];
        assert_eq!(r.state, DriveState::Partial);
        assert_eq!(r.src, Source::Diskutil);
        assert_eq!(r.os, Some(OsVerdict::Verified));
        assert_eq!(r.root, Some(true));
        assert_eq!(r.m, None);
        assert!(r.is_valid());
    }
}
