//! NVIDIA `nvidia-smi` CSV parser and query negotiation.
//!
//! **Status: fixture-only / unverified** — no NVIDIA GPU was available for live
//! probing during implementation. Confirm `--query-gpu` field names with
//! `nvidia-smi --help-query-gpu` on a real driver before treating as verified.

use std::path::{Path, PathBuf};
use std::time::Duration;

use penatia_plugin_host_monitor::gpu::{MAX_SAFE_INT, round1};

use crate::run::{self, RunError};

pub const QUERY_FULL: &str = "pci.bus_id,pci.device_id,driver_version,utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw,power.limit,clocks.current.graphics,clocks.max.graphics,name";
pub const QUERY_REDUCED: &str = "pci.bus_id,driver_version,utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw,power.limit,name";

const MIB: u64 = 1_048_576;
const TIMEOUT: Duration = Duration::from_millis(1_500);
const MAX_STDOUT: usize = 256 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct Reading {
    /// Normalized lowercase PCI slot `dddd:bb:dd.f` (e.g. `0000:01:00.0`).
    pub pci_addr: String,
    /// Optional lowercase `vvvv:dddd` parsed from `pci.device_id` (`0xDDDDVVVV`).
    pub pci_vendor_device: Option<String>,
    pub driver_version: Option<String>,
    pub util: Option<f64>,
    pub vram: Option<[u64; 2]>,
    pub temp: Option<f64>,
    pub power: Option<[Option<f64>; 2]>,
    pub clock: Option<[Option<f64>; 2]>,
    pub name: String,
}

/// Normalize an `nvidia-smi` `pci.bus_id` (often 8-digit domain `00000000:01:00.0`)
/// to Linux sysfs lowercase `dddd:bb:dd.f` (`0000:01:00.0`).
pub fn normalize_pci_addr(raw: &str) -> Option<String> {
    let s = raw.trim().to_ascii_lowercase();
    let mut parts = s.split(':');
    let domain = parts.next()?;
    let bus = parts.next()?;
    let dev_fn = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let domain_short = if domain.len() == 8 && domain.starts_with("0000") {
        &domain[4..]
    } else if domain.len() == 4 {
        domain
    } else {
        return None;
    };
    let (dev, func) = dev_fn.split_once('.')?;
    let hex_ok = |t: &str, len: usize| {
        t.len() == len && t.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    if hex_ok(domain_short, 4) && hex_ok(bus, 2) && hex_ok(dev, 2) && hex_ok(func, 1) {
        Some(format!("{domain_short}:{bus}:{dev}.{func}"))
    } else {
        None
    }
}

/// Parse NVIDIA `pci.device_id` (`0x268410DE` -> `10de:2684`, device in upper 16 bits, vendor in lower 16 bits).
fn parse_pci_device_id(raw: &str) -> Option<String> {
    let hex = raw
        .trim()
        .strip_prefix("0x")
        .or_else(|| raw.trim().strip_prefix("0X"))?;
    let val = u32::from_str_radix(hex, 16).ok()?;
    let vendor = val & 0xffff;
    let device = (val >> 16) & 0xffff;
    (vendor != 0 && device != 0).then(|| format!("{vendor:04x}:{device:04x}"))
}

fn is_missing(field: &str) -> bool {
    let f = field.trim();
    f.is_empty() || f.starts_with('[') || f.eq_ignore_ascii_case("N/A") || f == "-"
}

fn parse_f64(field: &str) -> Option<f64> {
    if is_missing(field) {
        return None;
    }
    field.trim().parse::<f64>().ok().filter(|v| v.is_finite())
}

fn parse_u64_mib(field: &str) -> Option<u64> {
    let f = parse_f64(field)?;
    if f < 0.0 {
        return None;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let mib = f.round() as u64;
    mib.checked_mul(MIB).filter(|bytes| *bytes <= MAX_SAFE_INT)
}

fn parse_line(line: &str, reduced: bool) -> Option<Reading> {
    let line = line.trim_end_matches('\r').trim();
    if line.is_empty() {
        return None;
    }
    let expected = if reduced { 9 } else { 12 };
    let parts: Vec<&str> = line.splitn(expected, ", ").collect();
    if parts.len() != expected {
        return None;
    }

    let pci_addr = normalize_pci_addr(parts[0])?;
    let (pci_vendor_device, offset) = if reduced {
        (None, 1)
    } else {
        (parse_pci_device_id(parts[1]), 2)
    };
    let drv_raw = parts[offset].trim();
    let driver_version = (!is_missing(drv_raw)).then(|| drv_raw.to_owned());
    let util = parse_f64(parts[offset + 1]).filter(|v| (0.0..=100.0).contains(v));
    let mem_used = parse_u64_mib(parts[offset + 2]);
    let mem_total = parse_u64_mib(parts[offset + 3]);
    let vram = match (mem_used, mem_total) {
        (Some(u), Some(t)) if t > 0 && u <= t => Some([u, t]),
        _ => None,
    };
    let temp = parse_f64(parts[offset + 4]).filter(|v| (-50.0..=200.0).contains(v));
    let p_draw = parse_f64(parts[offset + 5])
        .map(round1)
        .filter(|v| (0.0..=100_000.0).contains(v));
    let p_limit = parse_f64(parts[offset + 6])
        .map(round1)
        .filter(|v| *v > 0.0 && *v <= 100_000.0);
    let power = (p_draw.is_some() || p_limit.is_some()).then_some([p_draw, p_limit]);

    let (clock, name_idx) = if reduced {
        (None, offset + 7)
    } else {
        let c_act = parse_f64(parts[offset + 7]).filter(|v| (0.0..=100_000.0).contains(v));
        let c_max = parse_f64(parts[offset + 8]).filter(|v| (0.0..=100_000.0).contains(v));
        (
            (c_act.is_some() || c_max.is_some()).then_some([c_act, c_max]),
            offset + 9,
        )
    };

    let name = parts[name_idx].trim();
    let name = if is_missing(name) {
        "NVIDIA GPU".to_owned()
    } else {
        name.to_owned()
    };

    Some(Reading {
        pci_addr,
        pci_vendor_device,
        driver_version,
        util,
        vram,
        temp,
        power,
        clock,
        name,
    })
}

/// Parse full 12-column `nvidia-smi` CSV output.
pub fn parse(csv: &str) -> Vec<Reading> {
    csv.lines().filter_map(|l| parse_line(l, false)).collect()
}

/// Parse reduced 9-column `nvidia-smi` CSV output (after field negotiation).
pub fn parse_reduced(csv: &str) -> Vec<Reading> {
    csv.lines().filter_map(|l| parse_line(l, true)).collect()
}

/// Locate `nvidia-smi` without searching `PATH`.
pub fn find_binary(override_path: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = override_path {
        return (p.is_absolute() && p.is_file()).then(|| p.to_path_buf());
    }
    #[cfg(windows)]
    {
        if let Some(root) = std::env::var_os("SystemRoot") {
            let candidate = PathBuf::from(root).join("System32").join("nvidia-smi.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        for candidate in ["/usr/bin/nvidia-smi", "/usr/local/bin/nvidia-smi"] {
            let p = Path::new(candidate);
            if p.is_file() {
                return Some(p.to_path_buf());
            }
        }
        None
    }
}

fn mentions_invalid_field(stderr: &[u8], stdout: &[u8]) -> bool {
    let check = |bytes: &[u8]| {
        let s = String::from_utf8_lossy(bytes).to_ascii_lowercase();
        s.contains("not a valid field")
            || s.contains("invalid field")
            || s.contains("unknown field")
            || s.contains("field \"")
    };
    check(stderr) || check(stdout)
}

#[derive(Debug)]
pub enum QueryError {
    MissingBinary,
    Timeout,
    Failed,
}

#[derive(Default)]
pub struct Client {
    reduced: bool,
}

impl Client {
    pub fn query(&mut self, binary: &Path) -> Result<Vec<Reading>, QueryError> {
        self.query_with(binary, |bin, args| run::run(bin, args, TIMEOUT, MAX_STDOUT))
    }

    pub fn query_with<F>(&mut self, binary: &Path, mut exec: F) -> Result<Vec<Reading>, QueryError>
    where
        F: FnMut(&Path, &[&str]) -> Result<run::Output, RunError>,
    {
        let query = if self.reduced {
            QUERY_REDUCED
        } else {
            QUERY_FULL
        };
        let query_arg = format!("--query-gpu={query}");
        let args = [query_arg.as_str(), "--format=csv,noheader,nounits"];
        let out = match exec(binary, &args) {
            Ok(o) => o,
            Err(RunError::NotFound) => return Err(QueryError::MissingBinary),
            Err(RunError::Timeout) => return Err(QueryError::Timeout),
            Err(RunError::Io(_)) => return Err(QueryError::Failed),
        };
        if out.status.success() {
            if out.truncated {
                return Err(QueryError::Failed);
            }
            let text = String::from_utf8_lossy(&out.stdout);
            let readings = if self.reduced {
                parse_reduced(&text)
            } else {
                parse(&text)
            };
            return if readings.is_empty() {
                Err(QueryError::Failed)
            } else {
                Ok(readings)
            };
        }
        if !self.reduced && mentions_invalid_field(&out.stderr, &out.stdout) {
            self.reduced = true;
            let reduced_arg = format!("--query-gpu={QUERY_REDUCED}");
            let reduced_args = [reduced_arg.as_str(), "--format=csv,noheader,nounits"];
            let retry = match exec(binary, &reduced_args) {
                Ok(o) => o,
                Err(RunError::NotFound) => return Err(QueryError::MissingBinary),
                Err(RunError::Timeout) => return Err(QueryError::Timeout),
                Err(RunError::Io(_)) => return Err(QueryError::Failed),
            };
            if retry.status.success() {
                if retry.truncated {
                    return Err(QueryError::Failed);
                }
                let text = String::from_utf8_lossy(&retry.stdout);
                let readings = parse_reduced(&text);
                return if readings.is_empty() {
                    Err(QueryError::Failed)
                } else {
                    Ok(readings)
                };
            }
        }
        Err(QueryError::Failed)
    }

    #[cfg(test)]
    pub fn is_reduced(&self) -> bool {
        self.reduced
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn fixture(name: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/gpu")
            .join(name);
        std::fs::read_to_string(path).unwrap()
    }

    fn status_ok() -> std::process::ExitStatus {
        #[cfg(windows)]
        {
            Command::new("cmd")
                .args(["/C", "exit", "0"])
                .status()
                .unwrap()
        }
        #[cfg(not(windows))]
        {
            Command::new("true").status().unwrap()
        }
    }

    fn status_err() -> std::process::ExitStatus {
        #[cfg(windows)]
        {
            Command::new("cmd")
                .args(["/C", "exit", "1"])
                .status()
                .unwrap()
        }
        #[cfg(not(windows))]
        {
            Command::new("false").status().unwrap()
        }
    }

    #[test]
    fn parses_single_and_dual_gpu() {
        let single = parse(&fixture("nvidia-smi-single.csv"));
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].pci_addr, "0000:01:00.0");
        assert_eq!(single[0].pci_vendor_device.as_deref(), Some("10de:2684"));
        assert_eq!(single[0].driver_version.as_deref(), Some("560.35.03"));
        assert_eq!(single[0].util, Some(62.0));
        assert_eq!(single[0].vram, Some([8192 * MIB, 24564 * MIB]));
        assert_eq!(single[0].temp, Some(68.0));
        assert_eq!(single[0].power, Some([Some(312.4), Some(450.0)]));
        assert_eq!(single[0].clock, Some([Some(2520.0), Some(2850.0)]));
        assert_eq!(single[0].name, "NVIDIA GeForce RTX 4090");

        let dual = parse(&fixture("nvidia-smi-dual.csv"));
        assert_eq!(dual.len(), 2);
        assert_eq!(dual[1].pci_addr, "0000:02:00.0");
        assert_eq!(dual[1].name, "NVIDIA GeForce RTX 3090, Founders");
    }

    #[test]
    fn not_available_fields_are_null() {
        let rows = parse(&fixture("nvidia-smi-na.csv"));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].util, None);
        assert_eq!(rows[0].vram, None);
        assert_eq!(rows[0].temp, None);
        assert_eq!(rows[0].power, None);
        assert_eq!(rows[0].clock, None);
        assert_eq!(rows[0].name, "NVIDIA GeForce RTX 4090");

        // Sub-0.05 W power limit rounds to 0.0 and is dropped while keeping draw.
        let tiny = "00000000:01:00.0, 0x268410DE, 560.35.03, 62, 8192, 24564, 68, 312.40, 0.04, 2520, 2850, NVIDIA GeForce RTX 4090";
        let rows = parse(tiny);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].power, Some([Some(312.4), None]));
    }

    #[test]
    fn name_with_comma_keeps_columns() {
        let line = "00000000:01:00.0, 0x268410DE, 560.35.03, 50, 1000, 8000, 60, 120.0, 250.0, 1800, 2100, NVIDIA RTX, Pro, Edition";
        let rows = parse(line);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "NVIDIA RTX, Pro, Edition");
        assert_eq!(rows[0].clock, Some([Some(1800.0), Some(2100.0)]));
    }

    #[test]
    fn crlf_is_accepted() {
        let csv = fixture("nvidia-smi-single.csv").replace('\n', "\r\n");
        let rows = parse(&csv);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "NVIDIA GeForce RTX 4090");
    }

    #[test]
    fn mig_parent_has_no_utilization() {
        let rows = parse(&fixture("nvidia-smi-mig.csv"));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].util, None);
        assert_eq!(rows[0].vram, Some([1024 * MIB, 40960 * MIB]));
        assert_eq!(rows[0].temp, Some(42.0));
    }

    #[test]
    fn invalid_field_error_negotiates_a_reduced_query() {
        let mut client = Client::default();
        let mut calls = 0usize;
        let result = client
            .query_with(Path::new("/usr/bin/nvidia-smi"), |_, args| {
                calls += 1;
                if calls == 1 {
                    assert!(args[0].contains("clocks.current.graphics"));
                    Ok(run::Output {
                        status: status_err(),
                        stdout: Vec::new(),
                        stderr: b"Field \"clocks.max.graphics\" is not a valid field to query.\n"
                            .to_vec(),
                        truncated: false,
                    })
                } else {
                    assert!(!args[0].contains("clocks.current.graphics"));
                    assert!(!args[0].contains("pci.device_id"));
                    Ok(run::Output {
                        status: status_ok(),
                        stdout: b"00000000:01:00.0, 560.35.03, 40, 2048, 8192, 55, 110.5, 250.0, NVIDIA GeForce RTX 4070\n".to_vec(),
                        stderr: Vec::new(),
                        truncated: false,
                    })
                }
            })
            .unwrap();
        assert_eq!(calls, 2);
        assert!(client.is_reduced());
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].util, Some(40.0));
        assert_eq!(result[0].clock, None);

        // Next call uses the remembered reduced list directly.
        let mut second_calls = 0;
        let _ = client
            .query_with(Path::new("/usr/bin/nvidia-smi"), |_, args| {
                second_calls += 1;
                assert!(!args[0].contains("clocks.current.graphics"));
                Ok(run::Output {
                    status: status_ok(),
                    stdout: b"00000000:01:00.0, 560.35.03, 41, 2048, 8192, 55, 110.5, 250.0, NVIDIA GeForce RTX 4070\n".to_vec(),
                    stderr: Vec::new(),
                    truncated: false,
                })
            })
            .unwrap();
        assert_eq!(second_calls, 1);
    }

    #[test]
    fn driver_not_loaded_keeps_card_unavailable() {
        let mut client = Client::default();
        let err = client.query_with(Path::new("/usr/bin/nvidia-smi"), |_, _| {
            Ok(run::Output {
                status: status_err(),
                stdout: Vec::new(),
                stderr: b"NVIDIA-SMI has failed because it couldn't communicate with the NVIDIA driver.\n".to_vec(),
                truncated: false,
            })
        });
        assert!(matches!(err, Err(QueryError::Failed)));
        assert!(!client.is_reduced());
    }
}
