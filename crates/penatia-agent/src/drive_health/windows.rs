//! Windows PowerShell storage projection parser (compiled on all platforms under
//! `test`) and live spawn (under `#[cfg(windows)]`).

use std::collections::{BTreeSet, HashMap, HashSet};

use penatia_plugin_host_monitor::drive::{
    Bus, DriveRecord, DriveState, Kind, MAX_DRIVES_PER_SWEEP, MAX_MOUNTS, MAX_SAFE_INT, Metrics,
    OsVerdict, Reason, Source, sanitize_model, sanitize_sn,
};
use serde_json::Value;

use super::{IdentityInput, assign_ids};

#[cfg(windows)]
const PS_SCRIPT: &str = r#"$ErrorActionPreference = 'Stop'; $sys = if ($env:SystemDrive) { ($env:SystemDrive -replace ':','') } else { [System.Environment]::SystemDirectory.Substring(0,1) }; $disks = @(Get-PhysicalDisk | ForEach-Object { $rc = $null; try { $rc = $_ | Get-StorageReliabilityCounter -ErrorAction SilentlyContinue } catch {}; [pscustomobject]@{ DeviceId = "$($_.DeviceId)"; FriendlyName = "$($_.FriendlyName)"; SerialNumber = "$($_.SerialNumber)"; UniqueId = "$($_.UniqueId)"; Size = [uint64]$_.Size; MediaType = [int]$_.MediaType; BusType = [int]$_.BusType; HealthStatus = [int]$_.HealthStatus; Temperature = if ($rc) { $rc.Temperature } else { $null }; Wear = if ($rc) { $rc.Wear } else { $null }; PowerOnHours = if ($rc) { $rc.PowerOnHours } else { $null } } }); $diskInfo = @{}; Get-Disk | ForEach-Object { $diskInfo["$($_.Number)"] = @{ Serial = "$($_.SerialNumber)"; BusType = [int]$_.BusType } }; $parts = @(Get-Partition | Where-Object { $_.DriveLetter } | ForEach-Object { $di = $diskInfo["$($_.DiskNumber)"]; [pscustomobject]@{ DriveLetter = "$($_.DriveLetter)"; DiskNumber = [int]$_.DiskNumber; SerialNumber = if ($di) { $di.Serial } else { "" }; DiskBusType = if ($di) { $di.BusType } else { $null } } }); [pscustomobject]@{ disks = $disks; parts = $parts; system = $sys } | ConvertTo-Json -Depth 4 -Compress"#;

fn disks_array(val: &Value) -> Option<Vec<&Value>> {
    match val {
        Value::Array(arr) => Some(arr.iter().collect()),
        obj @ Value::Object(_) => Some(vec![obj]),
        _ => None,
    }
}

fn parts_array(val: &Value) -> Option<Vec<&Value>> {
    match val {
        Value::Array(arr) => Some(arr.iter().collect()),
        obj @ Value::Object(_) => Some(vec![obj]),
        Value::Null => Some(Vec::new()),
        _ => None,
    }
}

fn str_field(obj: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn map_media_type(raw: Option<u64>) -> Kind {
    match raw {
        Some(3) => Kind::Hdd,
        Some(4) => Kind::Ssd,
        _ => Kind::Unknown,
    }
}

/// Microsoft MSFT_Disk / MSFT_PhysicalDisk BusType values:
/// 7=USB, 10=SAS, 11=SATA, 12/13=SD/MMC, 14=Virtual, 15=File-Backed Virtual,
/// 16=Storage Spaces, 17=NVMe.
fn map_bus_type(raw: Option<u64>) -> Bus {
    match raw {
        Some(17) => Bus::Nvme,
        Some(11) => Bus::Sata,
        Some(10) => Bus::Sas,
        Some(7) => Bus::Usb,
        Some(12 | 13) => Bus::Mmc,
        Some(14..=16) => Bus::Virtual,
        _ => Bus::Other,
    }
}

fn is_virtual_bus(raw: Option<u64>) -> bool {
    matches!(raw, Some(14..=16))
}

fn map_health_status(raw: Option<u64>) -> Option<OsVerdict> {
    match raw {
        Some(0) => Some(OsVerdict::Healthy),
        Some(1) => Some(OsVerdict::Warning),
        Some(2) => Some(OsVerdict::Unhealthy),
        _ => None,
    }
}

struct WinDisk {
    device_id: String,
    node: String,
    model: Option<String>,
    serial: Option<String>,
    unique_id: Option<String>,
    cap: Option<u64>,
    kind: Kind,
    bus: Bus,
    is_storage_space: bool,
    os_verdict: Option<OsVerdict>,
    temp: Option<f64>,
    wear: Option<u8>,
    hours: Option<u64>,
}

/// Pure parser for the fixed PowerShell JSON object `{"disks":[...],"parts":[...],"system":"C"}`.
/// Returns `None` on malformed/incomplete JSON (including missing `disks` key or duplicate `DeviceId`),
/// distinguishing a valid empty disk list `{"disks":[]}` from enumeration failure.
pub fn parse_storage_json(json: &[u8], g: u32) -> Option<(Vec<DriveRecord>, bool)> {
    let root = serde_json::from_slice::<Value>(json).ok()?;
    let obj = root.as_object()?;
    let raw_disks = disks_array(obj.get("disks")?)?;
    let system_letter = str_field(obj, "system")
        .and_then(|s| s.chars().next())
        .filter(|c| c.is_ascii_alphabetic())
        .map(|c| c.to_ascii_uppercase());

    let mut seen_nodes = HashSet::new();
    let mut disks: Vec<WinDisk> = Vec::new();
    for raw in raw_disks {
        let d = raw.as_object()?;
        let device_id = d
            .get("DeviceId")
            .and_then(|v| {
                v.as_str()
                    .map(|s| s.trim().to_owned())
                    .or_else(|| v.as_u64().map(|n| n.to_string()))
            })
            .filter(|s| !s.is_empty())?;
        let node = format!("pd{device_id}");
        if node.len() > 16
            || !node
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return None;
        }
        // Reject duplicate device nodes so weak IDs and volume joins cannot collide.
        if !seen_nodes.insert(node.clone()) {
            return None;
        }
        let model = str_field(d, "FriendlyName");
        let serial = str_field(d, "SerialNumber");
        let unique_id = str_field(d, "UniqueId");
        let cap = d
            .get("Size")
            .and_then(Value::as_u64)
            .filter(|&c| c > 0 && c <= MAX_SAFE_INT);
        let kind = map_media_type(d.get("MediaType").and_then(Value::as_u64));
        let bus_raw = d.get("BusType").and_then(Value::as_u64);
        let bus = map_bus_type(bus_raw);
        let is_storage_space = is_virtual_bus(bus_raw)
            || model
                .as_deref()
                .is_some_and(|m| m.to_ascii_lowercase().contains("storage space"));
        let os_verdict = map_health_status(d.get("HealthStatus").and_then(Value::as_u64));
        let temp = d
            .get("Temperature")
            .and_then(Value::as_f64)
            .filter(|t| t.is_finite() && (-40.0..=150.0).contains(t));
        let wear = d
            .get("Wear")
            .and_then(Value::as_u64)
            .and_then(|v| u8::try_from(v).ok());
        let hours = d
            .get("PowerOnHours")
            .and_then(Value::as_u64)
            .filter(|&h| h <= MAX_SAFE_INT);

        disks.push(WinDisk {
            device_id,
            node,
            model,
            serial,
            unique_id,
            cap,
            kind,
            bus,
            is_storage_space,
            os_verdict,
            temp,
            wear,
            hours,
        });
    }

    disks.sort_by(|a, b| a.node.cmp(&b.node));

    // Compute serial uniqueness and hardware IDs across the FULL inventory
    // BEFORE truncating to 16 drives.
    let mut serial_counts: HashMap<&str, usize> = HashMap::new();
    for d in &disks {
        if !d.is_storage_space
            && let Some(sn) = d.serial.as_deref()
        {
            *serial_counts.entry(sn).or_insert(0) += 1;
        }
    }

    let mut mounts_by_idx: Vec<(bool, BTreeSet<String>)> =
        vec![(false, BTreeSet::new()); disks.len()];
    if let Some(parts_val) = obj.get("parts") {
        let parts = parts_array(parts_val)?;
        for raw in parts {
            let Some(p) = raw.as_object() else {
                continue;
            };
            // Exclude partitions backed by virtual/Storage Spaces logical disks before BOTH joins.
            let part_bus = p.get("DiskBusType").and_then(Value::as_u64);
            if is_virtual_bus(part_bus) {
                continue;
            }
            let Some(letter) = str_field(p, "DriveLetter")
                .and_then(|s| s.chars().next())
                .filter(|c| c.is_ascii_alphabetic())
                .map(|c| c.to_ascii_uppercase())
            else {
                continue;
            };
            let part_serial = str_field(p, "SerialNumber");
            let part_disk_num = p
                .get("DiskNumber")
                .and_then(Value::as_u64)
                .map(|n| n.to_string());

            let matched = part_serial
                .as_deref()
                .filter(|sn| serial_counts.get(sn).copied() == Some(1))
                .and_then(|sn| {
                    disks
                        .iter()
                        .position(|d| !d.is_storage_space && d.serial.as_deref() == Some(sn))
                })
                .or_else(|| {
                    // Only use DiskNumber fallback when serial is absent AND Get-Disk positively
                    // resolved a non-virtual DiskBusType (prevents linking unresolved logical disks).
                    if part_serial.is_some() || part_bus.is_none() {
                        return None;
                    }
                    let dn = part_disk_num.as_deref()?;
                    disks
                        .iter()
                        .position(|d| !d.is_storage_space && d.device_id == dn)
                });

            if let Some(idx) = matched {
                if Some(letter) == system_letter {
                    mounts_by_idx[idx].0 = true;
                } else {
                    mounts_by_idx[idx].1.insert(format!("{letter}:\\"));
                }
            }
        }
    }

    let id_inputs: Vec<IdentityInput<'_>> = disks
        .iter()
        .map(|d| IdentityInput {
            node: &d.node,
            wwid: d.unique_id.as_deref(),
            model: d.model.as_deref(),
            serial: d.serial.as_deref(),
            cap: d.cap,
        })
        .collect();
    let ids = assign_ids(&id_inputs);

    let more_drives = disks.len() > usize::from(MAX_DRIVES_PER_SWEEP);

    let records: Vec<DriveRecord> = disks
        .iter()
        .zip(ids)
        .zip(mounts_by_idx)
        .take(usize::from(MAX_DRIVES_PER_SWEEP))
        .map(|((d, (id, weak)), (is_root, mount_set))| {
            let mut mounts: Vec<String> = mount_set.into_iter().collect();
            let mut more = None;
            if mounts.len() > MAX_MOUNTS {
                mounts.truncate(MAX_MOUNTS);
                more = Some(true);
            }
            let metrics = Metrics {
                temp: d.temp,
                wear: d.wear,
                hours: d.hours,
                ..Metrics::default()
            };
            let has_metrics = !metrics.is_empty();
            DriveRecord {
                v: 1,
                g,
                id,
                node: d.node.clone(),
                model: d.model.as_deref().and_then(sanitize_model),
                sn: d.serial.as_deref().and_then(sanitize_sn),
                bus: d.bus,
                kind: d.kind,
                cap: d.cap,
                state: DriveState::Partial,
                reason: Some(if has_metrics {
                    Reason::Unsupported
                } else {
                    Reason::Permission
                }),
                src: Source::Windows,
                os: d.os_verdict,
                flags: None,
                weak: weak.then_some(true),
                age: 0,
                root: is_root.then_some(true),
                mounts,
                more,
                m: has_metrics.then_some(metrics),
            }
        })
        .collect();

    Some((records, more_drives))
}

#[cfg(windows)]
pub fn sweep(
    g: u32,
    _cfg: &super::Config,
    deadline: std::time::Instant,
) -> Result<(Vec<(DriveRecord, std::time::Instant)>, bool), Reason> {
    use super::run::{self, CMD_TIMEOUT, MAX_STDOUT, RunError};
    use std::path::PathBuf;

    let sys_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_owned());
    let ps = PathBuf::from(sys_root)
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    let out = run::run(
        &ps,
        &["-NoProfile", "-NonInteractive", "-Command", PS_SCRIPT],
        remaining.min(CMD_TIMEOUT),
        MAX_STDOUT,
    )
    .map_err(|e| match e {
        RunError::Timeout => Reason::Timeout,
        RunError::Spawn(_) => Reason::ToolMissing,
    })?;
    if !out.status.success() || out.stdout_truncated {
        return Err(Reason::Invalid);
    }
    let (records, more) = parse_storage_json(&out.stdout, g).ok_or(Reason::Invalid)?;
    let now = std::time::Instant::now();
    Ok((records.into_iter().map(|r| (r, now)).collect(), more))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const WIN_FIXTURE: &[u8] =
        include_bytes!("../../tests/fixtures/drive_health/windows_storage.json");

    #[test]
    fn equal_sized_disks_join_by_serial() {
        let (records, more) = parse_storage_json(WIN_FIXTURE, 1).unwrap();
        assert!(!more);
        assert_eq!(records.len(), 3);
        let d0 = records.iter().find(|r| r.node == "pd0").unwrap();
        let d1 = records.iter().find(|r| r.node == "pd1").unwrap();
        assert_eq!(d0.root, Some(true));
        assert!(d0.mounts.is_empty());
        assert_eq!(d1.root, None);
        assert_eq!(d1.mounts, vec!["D:\\"]);
        assert_ne!(d0.id, d1.id);

        // Mismatched DiskNumber with unique serial still joins to the right disk.
        let mismatched = br#"{
            "disks":[
                {"DeviceId":"0","FriendlyName":"Disk A","SerialNumber":"SER_AAA01","UniqueId":"u1","Size":1000,"MediaType":4,"BusType":17,"HealthStatus":0},
                {"DeviceId":"1","FriendlyName":"Disk B","SerialNumber":"SER_BBB02","UniqueId":"u2","Size":1000,"MediaType":4,"BusType":17,"HealthStatus":0}
            ],
            "parts":[
                {"DriveLetter":"C","DiskNumber":1,"SerialNumber":"SER_AAA01","DiskBusType":17}
            ],
            "system":"C"
        }"#;
        let (recs, _) = parse_storage_json(mismatched, 1).unwrap();
        assert_eq!(
            recs.iter().find(|r| r.node == "pd0").unwrap().root,
            Some(true)
        );
        assert_eq!(recs.iter().find(|r| r.node == "pd1").unwrap().root, None);
    }

    #[test]
    fn denied_reliability_counters_stay_null() {
        let (records, _) = parse_storage_json(WIN_FIXTURE, 1).unwrap();
        let d0 = records.iter().find(|r| r.node == "pd0").unwrap();
        assert_eq!(d0.state, DriveState::Partial);
        assert_eq!(d0.src, Source::Windows);
        assert_eq!(d0.os, Some(OsVerdict::Healthy));
        assert_eq!(d0.m, None);
        assert!(d0.is_valid());

        let d1 = records.iter().find(|r| r.node == "pd1").unwrap();
        assert_eq!(d1.os, Some(OsVerdict::Warning));
        let m = d1.m.as_ref().unwrap();
        assert_eq!(m.temp, Some(46.0));
        assert_eq!(m.wear, Some(12));
        assert_eq!(m.hours, Some(2100));
        assert_eq!(m.pass, None);
    }

    #[test]
    fn storage_spaces_letters_stay_unlinked() {
        let (records, _) = parse_storage_json(WIN_FIXTURE, 1).unwrap();
        let d2 = records.iter().find(|r| r.node == "pd2").unwrap();
        assert_eq!(d2.bus, Bus::Virtual);
        assert_eq!(d2.root, None);
        assert!(d2.mounts.is_empty());

        // BusType 16 (Storage Spaces), virtual disk with serial, virtual logical disk
        // overlapping physical disk number, and ambiguous serial all stay unlinked.
        let complex = br#"{
            "disks":[
                {"DeviceId":"0","FriendlyName":"Physical NVMe","SerialNumber":"DUP_SER01","UniqueId":"u0","Size":1000,"MediaType":4,"BusType":17,"HealthStatus":0},
                {"DeviceId":"1","FriendlyName":"Physical NVMe 2","SerialNumber":"DUP_SER01","UniqueId":"u1","Size":1000,"MediaType":4,"BusType":17,"HealthStatus":0},
                {"DeviceId":"2","FriendlyName":"Space Pool","SerialNumber":"VSPACE001","UniqueId":"u2","Size":4000,"MediaType":0,"BusType":16,"HealthStatus":0}
            ],
            "parts":[
                {"DriveLetter":"C","DiskNumber":2,"SerialNumber":"VSPACE001","DiskBusType":16},
                {"DriveLetter":"E","DiskNumber":0,"SerialNumber":"","DiskBusType":16},
                {"DriveLetter":"F","DiskNumber":0,"SerialNumber":"DUP_SER01","DiskBusType":17}
            ],
            "system":"C"
        }"#;
        let (recs, _) = parse_storage_json(complex, 1).unwrap();
        let pd2 = recs.iter().find(|r| r.node == "pd2").unwrap();
        assert_eq!(pd2.bus, Bus::Virtual);
        assert!(recs.iter().all(|r| r.root.is_none() && r.mounts.is_empty()));
    }

    #[test]
    fn rejects_empty_object_null_disks_malformed_rows_and_duplicate_device_ids() {
        for bad in [
            &b"{}"[..],
            br#"{"disks":null,"parts":[]}"#,
            br#"{"disks":[{}],"parts":[]}"#,
            br#"{"disks":[null,{"DeviceId":"1"}],"parts":[]}"#,
            br#"{"disks":[{"DeviceId":"bad/id"}],"parts":[]}"#,
        ] {
            assert!(
                parse_storage_json(bad, 1).is_none(),
                "must reject {}",
                String::from_utf8_lossy(bad)
            );
        }
        assert_eq!(
            parse_storage_json(br#"{"disks":[],"parts":[],"system":"C"}"#, 1)
                .unwrap()
                .0
                .len(),
            0
        );
        let dup = br#"{
            "disks":[
                {"DeviceId":"2","FriendlyName":"Disk","Size":1000,"MediaType":4,"BusType":17,"HealthStatus":0},
                {"DeviceId":"2","FriendlyName":"Disk","Size":1000,"MediaType":4,"BusType":17,"HealthStatus":0}
            ],
            "parts":[]
        }"#;
        assert!(parse_storage_json(dup, 1).is_none());
    }

    #[test]
    fn missing_get_disk_row_does_not_link_by_disk_number() {
        let missing_row = br#"{
            "disks":[
                {"DeviceId":"2","FriendlyName":"Physical Disk 2","SerialNumber":"","UniqueId":"u2","Size":1000,"MediaType":4,"BusType":11,"HealthStatus":0}
            ],
            "parts":[
                {"DriveLetter":"C","DiskNumber":2,"SerialNumber":"","DiskBusType":null}
            ],
            "system":"C"
        }"#;
        let (recs, _) = parse_storage_json(missing_row, 1).unwrap();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].root, None);
        assert!(recs[0].mounts.is_empty());
    }

    proptest! {
        #[test]
        fn prop_parse_never_panics_on_arbitrary_bytes(bytes in prop::collection::vec(any::<u8>(), 0..=2048)) {
            let _ = parse_storage_json(&bytes, 1);
        }

        #[test]
        fn prop_parsed_windows_records_are_always_wire_valid(
            model in "[ -~]{0,50}",
            serial in "[ -~]{0,20}",
            bus in 0u64..25u64,
            media in 0u64..10u64,
            health in 0u64..5u64,
            temp in prop::option::of(-100i64..250i64),
            wear in prop::option::of(0u64..300u64),
            size in any::<u64>(),
        ) {
            let obj = serde_json::json!({
                "disks": [{
                    "DeviceId": "0",
                    "FriendlyName": model,
                    "SerialNumber": serial,
                    "UniqueId": "",
                    "Size": size,
                    "MediaType": media,
                    "BusType": bus,
                    "HealthStatus": health,
                    "Temperature": temp,
                    "Wear": wear,
                    "PowerOnHours": 100
                }],
                "parts": [{"DriveLetter": "D", "DiskNumber": 0, "SerialNumber": serial, "DiskBusType": bus}],
                "system": "C"
            });
            if let Some((recs, _)) = parse_storage_json(&serde_json::to_vec(&obj).unwrap(), 1) {
                for r in recs {
                    prop_assert!(r.is_valid(), "invalid Windows record: {r:?}");
                }
            }
        }
    }
}
