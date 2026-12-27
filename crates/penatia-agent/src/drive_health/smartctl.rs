//! Pure smartctl `--json=c` parser (section 4.4).

use penatia_plugin_host_monitor::drive::{DriveState, MAX_SAFE_INT, Metrics, Reason};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq)]
pub struct SmartRead {
    pub state: DriveState,
    pub reason: Option<Reason>,
    pub flags: Option<u8>,
    pub metrics: Option<Metrics>,
    pub model_name: Option<String>,
    pub serial_number: Option<String>,
}

/// Interpret `smartctl --json=c` output without touching the host or panicking.
pub fn parse(json: &[u8]) -> SmartRead {
    let incompatible = || SmartRead {
        state: DriveState::Unavailable,
        reason: Some(Reason::ToolIncompatible),
        flags: None,
        metrics: None,
        model_name: None,
        serial_number: None,
    };

    let Ok(root) = serde_json::from_slice::<Value>(json) else {
        return incompatible();
    };
    let Some(obj) = root.as_object() else {
        return incompatible();
    };
    let Some(smartctl) = obj.get("smartctl").and_then(Value::as_object) else {
        return incompatible();
    };
    let Some(exit_raw) = smartctl.get("exit_status").and_then(Value::as_u64) else {
        return incompatible();
    };
    let Ok(exit_status) = u8::try_from(exit_raw) else {
        return incompatible();
    };

    let model_name = obj
        .get("model_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let serial_number = obj
        .get("serial_number")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let messages: Vec<&str> = smartctl
        .get("messages")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("string").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();

    let has_smart_status = obj.get("smart_status").and_then(Value::as_object).is_some();

    if exit_status & 0x02 != 0 {
        if !has_smart_status
            && messages.iter().any(|msg| {
                let upper = msg.to_ascii_uppercase();
                upper.contains("STANDBY") || upper.contains("SLEEP")
            })
        {
            return SmartRead {
                state: DriveState::Asleep,
                reason: None,
                flags: None,
                metrics: None,
                model_name,
                serial_number,
            };
        }
        if messages.iter().any(|msg| {
            let lower = msg.to_ascii_lowercase();
            lower.contains("permission denied") || lower.contains("operation not permitted")
        }) {
            return SmartRead {
                state: DriveState::Unavailable,
                reason: Some(Reason::Permission),
                flags: None,
                metrics: None,
                model_name,
                serial_number,
            };
        }
    }

    let raw_flags = exit_status & 0xF8;
    let flags = (raw_flags != 0).then_some(raw_flags);

    let nvme = obj
        .get("nvme_smart_health_information_log")
        .and_then(Value::as_object);

    // `pass`: false when exit bit 3 is set; otherwise only explicit boolean `smart_status.passed`.
    let pass = if exit_status & 0x08 != 0 {
        Some(false)
    } else {
        obj.get("smart_status")
            .and_then(|s| s.get("passed"))
            .and_then(Value::as_bool)
    };

    let temp = obj
        .get("temperature")
        .and_then(|t| t.get("current"))
        .and_then(Value::as_f64)
        .or_else(|| nvme.and_then(|n| n.get("temperature").and_then(Value::as_f64)))
        .filter(|t| t.is_finite() && (-40.0..=150.0).contains(t));

    let wear = nvme
        .and_then(|n| n.get("percentage_used"))
        .and_then(Value::as_u64)
        .or_else(|| {
            obj.get("endurance_used")
                .and_then(|e| e.get("current_percent"))
                .and_then(Value::as_u64)
        })
        .and_then(|v| u8::try_from(v).ok());

    let (mut realloc, mut pending, mut uncorr) = (None, None, None);
    if let Some(table) = obj
        .get("ata_smart_attributes")
        .and_then(|a| a.get("table"))
        .and_then(Value::as_array)
    {
        for entry in table {
            let Some(id) = entry.get("id").and_then(Value::as_u64) else {
                continue;
            };
            let Some(name) = entry.get("name").and_then(Value::as_str) else {
                continue;
            };
            let Some(raw_val) = entry
                .get("raw")
                .and_then(|r| r.get("value"))
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
            else {
                continue;
            };
            match (id, name) {
                (5, "Reallocated_Sector_Ct") => realloc = Some(raw_val),
                (197, "Current_Pending_Sector") => pending = Some(raw_val),
                (198, "Offline_Uncorrectable") => uncorr = Some(raw_val),
                _ => {}
            }
        }
    }

    let media = nvme
        .and_then(|n| n.get("media_errors"))
        .and_then(Value::as_u64)
        .filter(|&v| v <= MAX_SAFE_INT);

    let crit = nvme
        .and_then(|n| n.get("critical_warning"))
        .and_then(Value::as_u64)
        .and_then(|v| u8::try_from(v).ok());

    let hours = obj
        .get("power_on_time")
        .and_then(|p| p.get("hours"))
        .and_then(Value::as_u64)
        .or_else(|| {
            nvme.and_then(|n| n.get("power_on_hours"))
                .and_then(Value::as_u64)
        })
        .filter(|&v| v <= MAX_SAFE_INT);

    let written = nvme
        .and_then(|n| n.get("data_units_written"))
        .and_then(Value::as_u64)
        .and_then(|units| u128::from(units).checked_mul(512_000))
        .map(|bytes| bytes as f64)
        .filter(|b| b.is_finite() && *b >= 0.0);

    let metrics = Metrics {
        pass,
        temp,
        wear,
        realloc,
        pending,
        uncorr,
        media,
        crit,
        hours,
        written,
    };

    if metrics.is_empty() && flags.is_none() {
        return SmartRead {
            state: DriveState::Unavailable,
            reason: Some(Reason::Unsupported),
            flags: None,
            metrics: None,
            model_name,
            serial_number,
        };
    }

    SmartRead {
        state: DriveState::Ok,
        reason: None,
        flags,
        metrics: Some(metrics),
        model_name,
        serial_number,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const NVME_OK: &[u8] =
        include_bytes!("../../tests/fixtures/drive_health/smartctl_nvme_ok.json");
    const ATA_OK: &[u8] = include_bytes!("../../tests/fixtures/drive_health/smartctl_ata_ok.json");
    const ATA_FAIL: &[u8] =
        include_bytes!("../../tests/fixtures/drive_health/smartctl_ata_failing.json");
    const STANDBY: &[u8] =
        include_bytes!("../../tests/fixtures/drive_health/smartctl_standby.json");
    const PERM: &[u8] =
        include_bytes!("../../tests/fixtures/drive_health/smartctl_permission.json");

    #[test]
    fn parses_nvme_health_log() {
        let res = parse(NVME_OK);
        assert_eq!(res.state, DriveState::Ok);
        assert_eq!(res.reason, None);
        assert_eq!(res.flags, None);
        assert_eq!(res.model_name.as_deref(), Some("Example SSD 1TB"));
        assert_eq!(res.serial_number.as_deref(), Some("EXNVME00004B81"));
        let m = res.metrics.unwrap();
        assert_eq!(m.pass, Some(true));
        assert_eq!(m.temp, Some(42.0));
        assert_eq!(m.wear, Some(7));
        assert_eq!(m.media, Some(0));
        assert_eq!(m.crit, Some(0));
        assert_eq!(m.hours, Some(7800));
        assert_eq!(m.written, Some(1_000_000_000_000.0));
    }

    #[test]
    fn parses_ata_attributes_by_id_and_name() {
        let res = parse(ATA_OK);
        assert_eq!(res.state, DriveState::Ok);
        let m = res.metrics.unwrap();
        assert_eq!(m.pass, Some(true));
        assert_eq!(m.temp, Some(34.0));
        assert_eq!(m.wear, Some(12));
        assert_eq!(m.realloc, Some(2));
        assert_eq!(m.pending, Some(1));
        assert_eq!(m.uncorr, Some(0));
        assert_eq!(m.hours, Some(12_450));
    }

    #[test]
    fn ignores_repurposed_ata_attributes() {
        let json = br#"{
            "smartctl": {"exit_status": 0},
            "smart_status": {"passed": true},
            "ata_smart_attributes": {"table": [
                {"id": 5, "name": "Vendor_Flash_Block_Count", "raw": {"value": 999}},
                {"id": 197, "name": "Total_Pending_Custom", "raw": {"value": 77}},
                {"id": 198, "name": "Offline_Scan_Custom", "raw": {"value": 55}}
            ]}
        }"#;
        let res = parse(json);
        let m = res.metrics.unwrap();
        assert_eq!(m.realloc, None);
        assert_eq!(m.pending, None);
        assert_eq!(m.uncorr, None);
    }

    #[test]
    fn exit_bits_map_to_flags_and_failure() {
        let res = parse(ATA_FAIL);
        assert_eq!(res.state, DriveState::Ok);
        // 24 = 0x18 (bits 3 and 4).
        assert_eq!(res.flags, Some(0x18));
        let m = res.metrics.unwrap();
        assert_eq!(m.pass, Some(false));
        assert_eq!(m.realloc, Some(142));
        assert_eq!(m.pending, Some(8));
        assert_eq!(m.uncorr, Some(3));

        // Bit 3 forces pass=false even if smart_status is absent or passed=true.
        let bit3 = br#"{"smartctl":{"exit_status":8},"smart_status":{"passed":true}}"#;
        let r3 = parse(bit3);
        assert_eq!(r3.flags, Some(8));
        assert_eq!(r3.metrics.unwrap().pass, Some(false));
    }

    #[test]
    fn standby_is_asleep_not_failure() {
        let res = parse(STANDBY);
        assert_eq!(res.state, DriveState::Asleep);
        assert_eq!(res.reason, None);
        assert_eq!(res.flags, None);
        assert_eq!(res.metrics, None);
    }

    #[test]
    fn permission_denied_is_not_failure() {
        let res = parse(PERM);
        assert_eq!(res.state, DriveState::Unavailable);
        assert_eq!(res.reason, Some(Reason::Permission));
        assert_eq!(res.flags, None);
        assert_eq!(res.metrics, None);
    }

    #[test]
    fn non_json_is_tool_incompatible() {
        for raw in [
            &b"smartctl 6.6\n=== START OF INFORMATION SECTION ==="[..],
            b"{}",
            b"not json",
            b"",
        ] {
            let res = parse(raw);
            assert_eq!(res.state, DriveState::Unavailable);
            assert_eq!(res.reason, Some(Reason::ToolIncompatible));
            assert_eq!(res.metrics, None);
        }
    }

    #[test]
    fn nvme_written_bytes_use_512000_per_unit() {
        let json = br#"{
            "smartctl": {"exit_status": 0},
            "nvme_smart_health_information_log": {"data_units_written": 1953125}
        }"#;
        let res = parse(json);
        assert_eq!(res.metrics.unwrap().written, Some(1_000_000_000_000.0));
    }

    #[test]
    fn wear_above_100_is_preserved() {
        let json = br#"{
            "smartctl": {"exit_status": 0},
            "nvme_smart_health_information_log": {"percentage_used": 145}
        }"#;
        let res = parse(json);
        assert_eq!(res.metrics.unwrap().wear, Some(145));
    }

    proptest! {
        #[test]
        fn prop_parse_never_panics_on_arbitrary_bytes(bytes in prop::collection::vec(any::<u8>(), 0..=2048)) {
            let _ = parse(&bytes);
        }

        #[test]
        fn prop_structured_json_mutations_never_panic_and_keep_valid_metrics(
            exit_status in prop_oneof![Just(serde_json::json!(0)), Just(serde_json::json!(2)), Just(serde_json::json!(24)), Just(serde_json::json!(999)), Just(serde_json::json!("bad"))],
            temp in prop_oneof![Just(serde_json::json!(42)), Just(serde_json::json!(-999)), Just(serde_json::json!(999)), Just(serde_json::json!("hot")), Just(serde_json::Value::Null)],
            wear in prop_oneof![Just(serde_json::json!(15)), Just(serde_json::json!(300)), Just(serde_json::json!(-1)), Just(serde_json::Value::Null)],
            written in prop_oneof![Just(serde_json::json!(1953125)), Just(serde_json::json!(u64::MAX)), Just(serde_json::json!("many"))],
            attr_val in prop_oneof![Just(serde_json::json!(0)), Just(serde_json::json!(u64::MAX)), Just(serde_json::json!(-5))],
        ) {
            let obj = serde_json::json!({
                "smartctl": { "exit_status": exit_status, "messages": [{"string": "info"}] },
                "temperature": { "current": temp },
                "nvme_smart_health_information_log": {
                    "percentage_used": wear,
                    "data_units_written": written,
                    "media_errors": attr_val,
                    "critical_warning": wear,
                },
                "ata_smart_attributes": {
                    "table": [
                        {"id": 5, "name": "Reallocated_Sector_Ct", "raw": {"value": attr_val}},
                        {"id": 197, "name": "Current_Pending_Sector", "raw": {"value": attr_val}},
                    ]
                }
            });
            let res = parse(&serde_json::to_vec(&obj).unwrap());
            if let Some(m) = &res.metrics {
                prop_assert!(m.is_valid());
            }
            if let Some(f) = res.flags {
                prop_assert_eq!(f & 0x07, 0);
            }
        }

        #[test]
        fn prop_no_pass_without_explicit_true(
            exit_status in 0u8..=255u8,
            temp in prop::option::of(-100i64..=300i64),
            wear in prop::option::of(0u64..=500u64),
            smart_status_val in prop_oneof![
                Just(Value::Null),
                Just(serde_json::json!({})),
                Just(serde_json::json!({"passed": null})),
                Just(serde_json::json!({"passed": false})),
                Just(serde_json::json!({"passed": 1})),
                Just(serde_json::json!({"passed": "true"})),
                Just(serde_json::json!([true])),
            ]
        ) {
            let mut obj = serde_json::json!({
                "smartctl": { "exit_status": exit_status },
                "smart_status": smart_status_val,
            });
            if let Some(t) = temp {
                obj["temperature"] = serde_json::json!({ "current": t });
            }
            if let Some(w) = wear {
                obj["nvme_smart_health_information_log"] = serde_json::json!({ "percentage_used": w });
            }
            let bytes = serde_json::to_vec(&obj).unwrap();
            let res = parse(&bytes);
            if let Some(m) = res.metrics {
                prop_assert_ne!(m.pass, Some(true));
            }
        }
    }
}
