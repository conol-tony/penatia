//! macOS Apple Silicon IORegistry (`IOAccelerator`) GPU collector.
//!
//! Verified source on Apple M5 via `/usr/sbin/ioreg -r -c IOAccelerator -d 1 -l -w0`.

#[cfg(target_os = "macos")]
use std::path::Path;
#[cfg(target_os = "macos")]
use std::time::Duration;

use penatia_plugin_host_monitor::gpu::MAX_SAFE_INT;

#[cfg(target_os = "macos")]
use crate::run::{self, RunError};

#[derive(Clone, Debug, PartialEq)]
pub struct Reading {
    pub index: usize,
    pub model: String,
    pub driver: Option<String>,
    pub util: Option<f64>,
    pub shared_bytes: Option<u64>,
}

/// Complete checked result of one `ioreg -r -c IOAccelerator` scan.
///
/// `readings` contains every service node that reported a `"PerformanceStatistics"`
/// dictionary; `visible_ordinals` lists the ordinals of all `IOAccelerator` service
/// nodes present in the output so a previously known GPU whose statistics temporarily
/// vanish stays listed as `unavailable` rather than being falsely retired.
#[derive(Clone, Debug, PartialEq)]
pub struct Scan {
    pub readings: Vec<Reading>,
    pub visible_ordinals: Vec<usize>,
}

fn extract_quoted_value(line: &str, key: &str) -> Option<String> {
    let rest = line.split_once(key)?.1.trim_start();
    let rest = rest.strip_prefix('=')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    let val = rest[..end].trim();
    (!val.is_empty()).then(|| val.to_owned())
}

fn extract_dict_u64(line: &str, key: &str) -> Option<u64> {
    let rest = line.split_once(key)?.1;
    let token = rest.split([',', '}']).next()?.trim();
    token.parse::<u64>().ok()
}

fn extract_dict_f64(line: &str, key: &str) -> Option<f64> {
    let rest = line.split_once(key)?.1;
    let token = rest.split([',', '}']).next()?.trim();
    token.parse::<f64>().ok().filter(|v| v.is_finite())
}

/// Parse `/usr/sbin/ioreg -r -c IOAccelerator -d 1 -l -w0` output, distinguishing
/// confirmed absence (`""` -> `Ok(empty Scan)`) from malformed text or incomplete
/// output where visible `IOAccelerator` service nodes lost `"PerformanceStatistics"`.
pub fn parse_checked(ioreg: &str) -> Result<Scan, &'static str> {
    if ioreg.trim().is_empty() {
        return Ok(Scan {
            readings: Vec::new(),
            visible_ordinals: Vec::new(),
        });
    }
    let mut out = Vec::new();
    let mut visible_ordinals = Vec::new();
    let mut current_class: Option<String> = None;
    let mut current_model: Option<String> = None;
    let mut current_stats: Option<(Option<f64>, Option<u64>)> = None;
    let mut in_node = false;
    let mut service_index = 0usize;

    let flush = |out: &mut Vec<Reading>,
                 index: usize,
                 class: &mut Option<String>,
                 model: &mut Option<String>,
                 stats: &mut Option<(Option<f64>, Option<u64>)>| {
        if let Some((util, shared_bytes)) = stats.take() {
            out.push(Reading {
                index,
                model: model.take().unwrap_or_else(|| "Apple GPU".to_owned()),
                driver: class.take(),
                util,
                shared_bytes,
            });
        } else {
            *class = None;
            *model = None;
        }
    };

    for line in ioreg.lines() {
        if let Some((_, rest)) = line.split_once("<class ") {
            if in_node {
                flush(
                    &mut out,
                    service_index,
                    &mut current_class,
                    &mut current_model,
                    &mut current_stats,
                );
                service_index += 1;
            }
            in_node = true;
            visible_ordinals.push(service_index);
            current_class = rest
                .split(',')
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            current_model = None;
            current_stats = None;
            continue;
        }
        if !in_node {
            continue;
        }
        if line.contains("\"model\"")
            && let Some(m) = extract_quoted_value(line, "\"model\"")
        {
            current_model = Some(m);
        }
        if line.contains("\"PerformanceStatistics\"") {
            let util = extract_dict_f64(line, "\"Device Utilization %\"=")
                .filter(|v| (0.0..=100.0).contains(v));
            let shared =
                extract_dict_u64(line, "\"In use system memory\"=").filter(|v| *v <= MAX_SAFE_INT);
            current_stats = Some((util, shared));
        }
    }
    if in_node {
        flush(
            &mut out,
            service_index,
            &mut current_class,
            &mut current_model,
            &mut current_stats,
        );
    }

    if visible_ordinals.is_empty() {
        return Err("unrecognized ioreg output");
    }
    if out.is_empty() {
        return Err("IOAccelerator nodes missing PerformanceStatistics");
    }
    Ok(Scan {
        readings: out,
        visible_ordinals,
    })
}

/// Lenient wrapper returning the parsed readings (or empty on unrecognized/incomplete output).
pub fn parse(ioreg: &str) -> Vec<Reading> {
    parse_checked(ioreg).map(|s| s.readings).unwrap_or_default()
}

#[cfg(target_os = "macos")]
pub fn sample_ioreg() -> Result<Scan, RunError> {
    let out = run::run(
        Path::new("/usr/sbin/ioreg"),
        &["-r", "-c", "IOAccelerator", "-d", "1", "-l", "-w0"],
        Duration::from_millis(1_500),
        256 * 1024,
    )?;
    if !out.status.success() {
        return Err(RunError::Io(std::io::Error::other("ioreg failed")));
    }
    if out.truncated {
        return Err(RunError::Io(std::io::Error::other(
            "ioreg output truncated",
        )));
    }
    parse_checked(&String::from_utf8_lossy(&out.stdout))
        .map_err(|msg| RunError::Io(std::io::Error::other(msg)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn fixture(name: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/gpu")
            .join(name);
        std::fs::read_to_string(path).unwrap()
    }

    #[test]
    fn agx_reports_utilization_and_shared_memory() {
        let readings = parse(&fixture("ioreg-agx-m5.txt"));
        assert_eq!(readings.len(), 1);
        assert_eq!(readings[0].index, 0);
        assert_eq!(readings[0].model, "Apple M5");
        assert_eq!(readings[0].driver.as_deref(), Some("AGXAcceleratorG17G"));
        assert_eq!(readings[0].util, Some(47.0));
        assert_eq!(readings[0].shared_bytes, Some(2_021_539_840));
    }

    #[test]
    fn renderer_and_tiler_are_not_added() {
        let raw = r#"+-o AGXAcceleratorG17G  <class AGXAcceleratorG17G, id 0x1, registered>
    {
      "model" = "Apple M5"
      "PerformanceStatistics" = {"Renderer Utilization %"=40,"Tiler Utilization %"=30,"Alloc system memory"=9999999}
    }"#;
        let readings = parse(raw);
        assert_eq!(readings.len(), 1);
        assert_eq!(readings[0].util, None);
        assert_eq!(readings[0].shared_bytes, None);
    }

    #[test]
    fn missing_statistics_yield_nulls() {
        let no_stats_node = r#"+-o AGXAcceleratorG17G  <class AGXAcceleratorG17G, id 0x1, registered>
    {
      "model" = "Apple M5"
    }"#;
        assert!(parse(no_stats_node).is_empty());

        let empty_stats = r#"+-o AGXAcceleratorG17G  <class AGXAcceleratorG17G, id 0x1, registered>
    {
      "PerformanceStatistics" = {}
    }"#;
        let readings = parse(empty_stats);
        assert_eq!(readings.len(), 1);
        assert_eq!(readings[0].model, "Apple GPU");
        assert_eq!(readings[0].util, None);
        assert_eq!(readings[0].shared_bytes, None);

        // Losing stats on node 0 must NOT shift node 1's service ordinal.
        let two_nodes = r#"+-o AGXAcceleratorG17G  <class AGXAcceleratorG17G, id 0x1, registered>
    {
      "model" = "Apple M5"
    }
+-o AGXAcceleratorG17G  <class AGXAcceleratorG17G, id 0x2, registered>
    {
      "model" = "Apple M5"
      "PerformanceStatistics" = {"Device Utilization %"=33}
    }"#;
        let scan = parse_checked(two_nodes).unwrap();
        assert_eq!(scan.visible_ordinals, vec![0, 1]);
        assert_eq!(scan.readings.len(), 1);
        assert_eq!(scan.readings[0].index, 1);

        // parse_checked distinguishes confirmed empty from unrecognized text and missing stats.
        let empty = parse_checked("  \n").unwrap();
        assert!(empty.readings.is_empty());
        assert!(empty.visible_ordinals.is_empty());
        assert!(parse_checked("unexpected error message").is_err());
        assert!(parse_checked(no_stats_node).is_err());
    }
}
