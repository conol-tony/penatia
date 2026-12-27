//! macOS drive health parsers (`system_profiler`, `diskutil` plist-as-JSON) and live sweep.

#[cfg(target_os = "macos")]
use std::collections::{BTreeSet, HashMap};
#[cfg(target_os = "macos")]
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::time::Instant;

use penatia_plugin_host_monitor::drive::{
    Bus, DriveRecord, DriveState, Kind, MAX_DRIVES_PER_SWEEP, MAX_SAFE_INT, OsVerdict, Reason,
    Source, sanitize_model, sanitize_sn,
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

/// Strictly parse whole-disk BSD name (`disk0`) or complete slice syntax
/// (`disk0s2`, `disk3s1s1`). Rejects trailing junk like `disk0junk` or `disk0s`.
pub fn whole_disk_name(dev: &str) -> Option<String> {
    let name = dev.trim().strip_prefix("/dev/").unwrap_or(dev.trim());
    let rest = name.strip_prefix("disk")?;
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 {
        return None;
    }
    let digits = &rest[..i];
    // Remaining suffix (if any) must be one or more `s<digits>` slice components.
    while i < bytes.len() {
        if bytes[i] != b's' {
            return None;
        }
        i += 1;
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return None;
        }
    }
    let whole = format!("disk{digits}");
    (whole.len() <= 16).then_some(whole)
}

fn is_whole_bsd_disk(s: &str) -> bool {
    whole_disk_name(s).as_deref() == Some(s)
}

fn is_physical_disk_entry(obj: &serde_json::Map<String, Value>) -> bool {
    const DISK_FIELDS: &[&str] = &[
        "device_model",
        "device_serial",
        "size_in_bytes",
        "size",
        "smart_status",
        "spsata_medium_type",
        "removable_media",
        "detachable_drive",
        "volumes",
        "partition_map_type",
        "device_revision",
    ];
    DISK_FIELDS.iter().any(|k| obj.contains_key(*k))
}

fn collect_items(val: &Value, bus: Bus, out: &mut Vec<MacDisk>) -> Result<(), Reason> {
    let arr = val.as_array().ok_or(Reason::Invalid)?;
    for item in arr {
        let obj = item.as_object().ok_or(Reason::Invalid)?;
        if obj.contains_key("bsd_name") || is_physical_disk_entry(obj) {
            let bsd = obj
                .get("bsd_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| is_whole_bsd_disk(s))
                .ok_or(Reason::Invalid)?;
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
            collect_items(items, bus, out)?;
        }
    }
    Ok(())
}

/// Strictly parse `system_profiler -json SPNVMeDataType SPSerialATADataType`.
/// Distinguishes a valid empty list (`{"SPNVMeDataType":[],"SPSerialATADataType":[]}`)
/// from malformed/truncated output (`Err(Reason::Invalid)`).
pub fn parse_system_profiler(json: &[u8]) -> Result<Vec<MacDisk>, Reason> {
    let root = serde_json::from_slice::<Value>(json).map_err(|_| Reason::Invalid)?;
    let obj = root.as_object().ok_or(Reason::Invalid)?;
    let nvme = obj.get("SPNVMeDataType");
    let sata = obj.get("SPSerialATADataType");
    let has_valid_section = nvme.is_some_and(Value::is_array) || sata.is_some_and(Value::is_array);
    if !has_valid_section {
        return Err(Reason::Invalid);
    }
    if nvme.is_some_and(|v| !v.is_array()) || sata.is_some_and(|v| !v.is_array()) {
        return Err(Reason::Invalid);
    }
    let mut out = Vec::new();
    if let Some(v) = nvme {
        collect_items(v, Bus::Nvme, &mut out)?;
    }
    if let Some(v) = sata {
        collect_items(v, Bus::Sata, &mut out)?;
    }
    out.sort_by(|a, b| a.bsd_name.cmp(&b.bsd_name));
    for pair in out.windows(2) {
        if pair[0].bsd_name == pair[1].bsd_name && pair[0] != pair[1] {
            return Err(Reason::Invalid);
        }
    }
    out.dedup_by(|a, b| a.bsd_name == b.bsd_name);
    Ok(out)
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
/// Assigns hardware IDs over the FULL inventory BEFORE limiting to `MAX_DRIVES_PER_SWEEP` so
/// duplicate identities spanning the 16-drive limit still downgrade consistently.
pub fn build_records(
    g: u32,
    all_disks: &[MacDisk],
    mounts_by_disk: &std::collections::HashMap<String, (bool, Vec<String>)>,
    smart_by_disk: &std::collections::HashMap<String, Result<SmartRead, Reason>>,
) -> Vec<DriveRecord> {
    let id_inputs: Vec<IdentityInput<'_>> = all_disks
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

    all_disks
        .iter()
        .zip(ids)
        .take(usize::from(MAX_DRIVES_PER_SWEEP))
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
                        model: smart
                            .model_name
                            .as_deref()
                            .or(disk.model.as_deref())
                            .and_then(sanitize_model),
                        sn: smart
                            .serial_number
                            .as_deref()
                            .or(disk.serial.as_deref())
                            .and_then(sanitize_sn),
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
                Some(Err(Reason::Timeout)) => DriveRecord {
                    v: 1,
                    g,
                    id,
                    node: disk.bsd_name.clone(),
                    model: disk.model.as_deref().and_then(sanitize_model),
                    sn: disk.serial.as_deref().and_then(sanitize_sn),
                    bus: disk.bus,
                    kind: disk.kind,
                    cap: disk.cap,
                    state: DriveState::Unavailable,
                    reason: Some(Reason::Timeout),
                    src: Source::Smartctl,
                    os: disk.os_verdict,
                    flags: None,
                    weak: weak.then_some(true),
                    age: 0,
                    root: is_root.then_some(true),
                    mounts,
                    more: None,
                    m: None,
                },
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
) -> Result<(Vec<(DriveRecord, Instant)>, bool), Reason> {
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
    if !sp.status.success() || sp.stdout_truncated {
        return Err(Reason::Invalid);
    }
    let all_disks = parse_system_profiler(&sp.stdout)?;
    let more = all_disks.len() > usize::from(MAX_DRIVES_PER_SWEEP);
    let probed_disks = &all_disks[..all_disks.len().min(usize::from(MAX_DRIVES_PER_SWEEP))];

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
        if !plist.status.success() || plist.stdout_truncated {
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
        if !json.status.success() || json.stdout_truncated {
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
    let mut probed_at: HashMap<String, Instant> = HashMap::new();
    if let Some(bin) = find_smartctl(cfg.smartctl_override.as_deref()) {
        for disk in probed_disks {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                smart_by_disk.insert(disk.bsd_name.clone(), Err(Reason::Timeout));
                probed_at.insert(disk.bsd_name.clone(), Instant::now());
                continue;
            }
            let args: Vec<&str> = if disk.bus == Bus::Nvme {
                vec!["--json=c", "-x", &disk.bsd_name]
            } else {
                vec!["--json=c", "-n", "standby", "-x", &disk.bsd_name]
            };
            match run::run(&bin, &args, rem.min(CMD_TIMEOUT), MAX_STDOUT) {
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
            probed_at.insert(disk.bsd_name.clone(), Instant::now());
        }
    }

    let fallback_now = Instant::now();
    Ok((
        build_records(g, &all_disks, &mounts_by_disk, &smart_by_disk)
            .into_iter()
            .map(|r| {
                let ts = probed_at.get(&r.node).copied().unwrap_or(fallback_now);
                (r, ts)
            })
            .collect(),
        more,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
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
        assert_eq!(whole_disk_name("disk0junk"), None);
        assert_eq!(whole_disk_name("disk0s"), None);
        assert_eq!(whole_disk_name("disk0s1a"), None);
    }

    #[test]
    fn verified_maps_to_os_only_and_timeout_is_unavailable() {
        let disks = parse_system_profiler(SP_FIXTURE).unwrap();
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

        // Timeout reports Unavailable / Timeout rather than Partial / Diskutil.
        let mut timed_out = HashMap::new();
        timed_out.insert("disk0".into(), Err(Reason::Timeout));
        let t_records = build_records(2, &disks, &mounts, &timed_out);
        assert_eq!(t_records[0].state, DriveState::Unavailable);
        assert_eq!(t_records[0].reason, Some(Reason::Timeout));
        assert_eq!(t_records[0].src, Source::Smartctl);
        assert!(t_records[0].is_valid());
    }

    #[test]
    fn rejects_truncated_or_malformed_profiler_output() {
        assert!(parse_system_profiler(b"").is_err());
        assert!(parse_system_profiler(b"{\"SPNVMeDataType\":").is_err());
        assert!(parse_system_profiler(b"{}").is_err());
        // Malformed container type and malformed bsd_name must fail, not return Ok([]).
        assert!(parse_system_profiler(br#"{"SPNVMeDataType":[{"_items":42}]}"#).is_err());
        assert!(
            parse_system_profiler(br#"{"SPNVMeDataType":[{"_items":[{"bsd_name":"disk0junk"}]}]}"#)
                .is_err()
        );
        assert!(parse_system_profiler(br#"{"SPNVMeDataType":[null]}"#).is_err());
        // Physical disk entry missing `bsd_name` must error rather than returning Ok([]).
        let mut missing_bsd: Value = serde_json::from_slice(SP_FIXTURE).unwrap();
        missing_bsd["SPNVMeDataType"][0]["_items"][0]
            .as_object_mut()
            .unwrap()
            .remove("bsd_name");
        assert_eq!(
            parse_system_profiler(&serde_json::to_vec(&missing_bsd).unwrap()),
            Err(Reason::Invalid)
        );
        // Conflicting duplicate BSD entries must error.
        assert_eq!(
            parse_system_profiler(
                br#"{"SPNVMeDataType":[{"_items":[
                    {"bsd_name":"disk0","device_model":"Model A","device_serial":"SER1"},
                    {"bsd_name":"disk0","device_model":"Model B","device_serial":"SER2"}
                ]}],"SPSerialATADataType":[]}"#
            ),
            Err(Reason::Invalid)
        );
        // Valid empty sections and empty controller containers stay Ok([]).
        assert_eq!(
            parse_system_profiler(br#"{"SPNVMeDataType":[],"SPSerialATADataType":[]}"#).unwrap(),
            vec![]
        );
        assert_eq!(
            parse_system_profiler(
                br#"{"SPNVMeDataType":[{"_name":"Apple Fabric","_items":[]}],"SPSerialATADataType":[{"_name":"Apple AHCI Controller"}]}"#
            )
            .unwrap(),
            vec![]
        );
    }

    #[test]
    fn duplicate_spanning_16_drive_limit_becomes_weak() {
        let mut disks: Vec<MacDisk> = (0..17)
            .map(|i| MacDisk {
                bsd_name: format!("disk{i}"),
                model: Some(format!("Model {i}")),
                serial: Some(format!("SER0000{i:02}")),
                cap: Some(1_000_000_000),
                bus: Bus::Nvme,
                kind: Kind::Ssd,
                os_verdict: Some(OsVerdict::Verified),
            })
            .collect();
        // Positions 0 and 16 share the exact same model and serial across the 16-drive cutoff.
        disks[0].model = Some("Clone SSD".into());
        disks[0].serial = Some("DUP_SERIAL_1".into());
        disks[16].model = Some("Clone SSD".into());
        disks[16].serial = Some("DUP_SERIAL_1".into());

        let recs = build_records(1, &disks, &HashMap::new(), &HashMap::new());
        assert_eq!(recs.len(), 16);
        assert_eq!(
            recs[0].weak,
            Some(true),
            "duplicate spanning 16-drive limit must downgrade to weak"
        );
    }

    proptest! {
        #[test]
        fn prop_macos_parsers_never_panic_and_emit_valid_records(
            bsd in prop_oneof!["disk[0-9]{1,2}", "disk0junk", "bad"],
            model in "[ -~\\u{0000}-\\u{00ff}]{0,60}",
            serial in "[ -~]{0,20}",
            cap in any::<u64>(),
            smart_status in prop_oneof![Just("Verified"), Just("Failing"), Just("Not Supported"), Just("")],
        ) {
            let json = serde_json::json!({
                "SPNVMeDataType": [{
                    "_items": [{
                        "bsd_name": bsd,
                        "device_model": model,
                        "device_serial": serial,
                        "size_in_bytes": cap,
                        "smart_status": smart_status,
                    }]
                }],
                "SPSerialATADataType": []
            });
            if let Ok(disks) = parse_system_profiler(&serde_json::to_vec(&json).unwrap()) {
                let records = build_records(1, &disks, &HashMap::new(), &HashMap::new());
                for r in records {
                    prop_assert!(r.is_valid(), "invalid macOS record: {r:?}");
                }
            }
        }

        #[test]
        fn prop_diskutil_parser_never_panics(bytes in prop::collection::vec(any::<u8>(), 0..=512)) {
            let _ = parse_diskutil_json(&bytes);
        }
    }
}
