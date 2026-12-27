//! Windows PowerShell storage projection parser (compiled on all platforms under
//! `test`) and live spawn (under `#[cfg(windows)]`).

use std::collections::{BTreeSet, HashMap};

use penatia_plugin_host_monitor::drive::{
    Bus, DriveRecord, DriveState, Kind, MAX_DRIVES_PER_SWEEP, MAX_MOUNTS, MAX_SAFE_INT, Metrics,
    OsVerdict, Reason, Source, sanitize_model, sanitize_sn,
};
use serde_json::Value;

use super::{IdentityInput, assign_ids};

#[cfg(windows)]
const PS_SCRIPT: &str = r#"$sys = ($env:SystemDrive -replace ':',''); $disks = @(Get-PhysicalDisk | ForEach-Object { $rc = $null; try { $rc = $_ | Get-StorageReliabilityCounter -ErrorAction SilentlyContinue } catch {}; [pscustomobject]@{ DeviceId = "$($_.DeviceId)"; FriendlyName = "$($_.FriendlyName)"; SerialNumber = "$($_.SerialNumber)"; UniqueId = "$($_.UniqueId)"; Size = [uint64]$_.Size; MediaType = [int]$_.MediaType; BusType = [int]$_.BusType; HealthStatus = [int]$_.HealthStatus; Temperature = if ($rc) { $rc.Temperature } else { $null }; Wear = if ($rc) { $rc.Wear } else { $null }; PowerOnHours = if ($rc) { $rc.PowerOnHours } else { $null } } }); $diskSerial = @{}; Get-Disk | ForEach-Object { $diskSerial["$($_.Number)"] = "$($_.SerialNumber)" }; $parts = @(Get-Partition | Where-Object { $_.DriveLetter } | ForEach-Object { [pscustomobject]@{ DriveLetter = "$($_.DriveLetter)"; DiskNumber = [int]$_.DiskNumber; SerialNumber = $diskSerial["$($_.DiskNumber)"] } }); [pscustomobject]@{ disks = $disks; parts = $parts; system = $sys } | ConvertTo-Json -Depth 4 -Compress"#;

fn array_or_single(val: Option<&Value>) -> Vec<&Value> {
    match val {
        Some(Value::Array(arr)) => arr.iter().collect(),
        Some(obj @ Value::Object(_)) => vec![obj],
        _ => Vec::new(),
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

fn map_bus_type(raw: Option<u64>) -> Bus {
    match raw {
        Some(17) => Bus::Nvme,
        Some(11) => Bus::Sata,
        Some(10) => Bus::Sas,
        Some(7) => Bus::Usb,
        Some(12 | 13) => Bus::Mmc,
        Some(14 | 15) => Bus::Virtual,
        _ => Bus::Other,
    }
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
pub fn parse_storage_json(json: &[u8], g: u32) -> Option<(Vec<DriveRecord>, bool)> {
    let root = serde_json::from_slice::<Value>(json).ok()?;
    let obj = root.as_object()?;
    let system_letter = str_field(obj, "system")
        .and_then(|s| s.chars().next())
        .filter(|c| c.is_ascii_alphabetic())
        .map(|c| c.to_ascii_uppercase());

    let mut disks: Vec<WinDisk> = Vec::new();
    for raw in array_or_single(obj.get("disks")) {
        let Some(d) = raw.as_object() else {
            continue;
        };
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
            continue;
        }
        let model = str_field(d, "FriendlyName");
        let serial = str_field(d, "SerialNumber");
        let unique_id = str_field(d, "UniqueId");
        let cap = d
            .get("Size")
            .and_then(Value::as_u64)
            .filter(|&c| c > 0 && c <= MAX_SAFE_INT);
        let kind = map_media_type(d.get("MediaType").and_then(Value::as_u64));
        let bus = map_bus_type(d.get("BusType").and_then(Value::as_u64));
        let is_storage_space = bus == Bus::Virtual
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
    let more_drives = disks.len() > usize::from(MAX_DRIVES_PER_SWEEP);
    disks.truncate(usize::from(MAX_DRIVES_PER_SWEEP));

    // Count serial uniqueness among disks.
    let mut serial_counts: HashMap<&str, usize> = HashMap::new();
    for d in &disks {
        if let Some(sn) = d.serial.as_deref() {
            *serial_counts.entry(sn).or_insert(0) += 1;
        }
    }

    let mut mounts_by_idx: Vec<(bool, BTreeSet<String>)> =
        vec![(false, BTreeSet::new()); disks.len()];
    for raw in array_or_single(obj.get("parts")) {
        let Some(p) = raw.as_object() else {
            continue;
        };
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
            .and_then(|sn| disks.iter().position(|d| d.serial.as_deref() == Some(sn)))
            .or_else(|| {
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

    let records = disks
        .iter()
        .zip(ids)
        .zip(mounts_by_idx)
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
) -> Result<(Vec<DriveRecord>, bool), Reason> {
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
    parse_storage_json(&out.stdout, g).ok_or(Reason::Invalid)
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
    }

    proptest! {
        #[test]
        fn prop_parse_never_panics_on_arbitrary_bytes(bytes in prop::collection::vec(any::<u8>(), 0..=2048)) {
            let _ = parse_storage_json(&bytes, 1);
        }
    }
}
