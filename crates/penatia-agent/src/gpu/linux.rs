//! Linux sysfs GPU inventory and collectors: Mali (verified), Intel i915 (verified),
//! Intel xe (fixture-only), AMD amdgpu (fixture-only), Jetson (fixture-only),
//! and NVIDIA PCI inventory (fixture-only, joined with `nvidia-smi`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use penatia_plugin_host_monitor::gpu::{
    Gpu, GpuKind, MAX_SAFE_INT, MemKind, State, UtilSource, Vendor, round1,
};

use super::gpu_id;
use super::nvidia;

const MAX_SYSFS_READ: usize = 4096;
const INVENTORY_TTL_MS: u64 = 60_000;
const ALLOWED_DRM_DRIVERS: [&str; 4] = ["i915", "xe", "amdgpu", "nvidia"];

/// Read at most `MAX_SYSFS_READ` bytes from a sysfs/proc file.
fn read_bounded(path: &Path) -> io::Result<String> {
    let file = File::open(path)?;
    let mut buf = Vec::new();
    file.take(MAX_SYSFS_READ as u64).read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn read_optional_trimmed(path: &Path) -> io::Result<Option<String>> {
    match read_bounded(path) {
        Ok(s) => {
            let t = s.trim();
            Ok((!t.is_empty()).then(|| t.to_owned()))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn read_trimmed(path: &Path) -> Option<String> {
    read_optional_trimmed(path).ok().flatten()
}

fn read_u64(path: &Path) -> Option<u64> {
    read_trimmed(path)?.parse::<u64>().ok()
}

fn read_i64(path: &Path) -> Option<i64> {
    read_trimmed(path)?.parse::<i64>().ok()
}

fn read_f64(path: &Path) -> Option<f64> {
    read_trimmed(path)?
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
}

/// Strict Mali devfreq `load` parser: exact grammar `^(\d+)@(\d+)Hz$`.
pub fn parse_devfreq_load(raw: &str) -> Option<(u64, u64)> {
    let s = raw.trim();
    let body = s.strip_suffix("Hz")?;
    let (load_s, freq_s) = body.split_once('@')?;
    if load_s.is_empty()
        || freq_s.is_empty()
        || !load_s.bytes().all(|b| b.is_ascii_digit())
        || !freq_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some((load_s.parse().ok()?, freq_s.parse().ok()?))
}

/// Compute Intel RC6 "Powered up" (`awake`) percentage from two residency counters.
///
/// Returns `None` on zero interval or counter regression.
pub fn compute_awake(prev_rc6_ms: u64, curr_rc6_ms: u64, dt_ms: u64) -> Option<f64> {
    if dt_ms == 0 || curr_rc6_ms < prev_rc6_ms {
        return None;
    }
    let delta = curr_rc6_ms - prev_rc6_ms;
    #[allow(clippy::cast_precision_loss)]
    let awake = 100.0 * (1.0 - (delta as f64 / dt_ms as f64));
    if !awake.is_finite() {
        return None;
    }
    Some(round1(awake.clamp(0.0, 100.0)))
}

pub mod pci_ids {
    use std::collections::HashMap;
    use std::fs;
    use std::path::Path;

    /// Pure `pci.ids` lookup for lowercase 4-hex `vendor` and `device`.
    pub fn lookup_in(content: &str, vendor: &str, device: &str) -> Option<String> {
        let vendor = vendor.to_ascii_lowercase();
        let device = device.to_ascii_lowercase();
        let mut in_vendor = false;
        for line in content.lines() {
            let line = line.trim_end_matches('\r');
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if !line.starts_with('\t') {
                // New vendor or class section (`C 03 ...`).
                if let Some(rest) = line.strip_prefix(vendor.as_str())
                    && rest.starts_with("  ")
                {
                    in_vendor = true;
                } else {
                    if in_vendor {
                        break;
                    }
                    in_vendor = false;
                }
            } else if in_vendor
                && !line.starts_with("\t\t")
                && let Some(rest) = line.strip_prefix('\t')
                && let Some(name) = rest.strip_prefix(device.as_str())
                && let Some(name) = name.strip_prefix("  ")
            {
                let trimmed = name.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
        }
        None
    }

    /// Cached PCI IDs table read once from `/usr/share/hwdata/pci.ids` or `/usr/share/misc/pci.ids`.
    #[derive(Default)]
    pub struct Table {
        loaded: bool,
        raw: Option<String>,
        cache: HashMap<(String, String), Option<String>>,
    }

    impl Table {
        pub fn lookup(&mut self, root: &Path, vendor: &str, device: &str) -> Option<String> {
            let key = (vendor.to_ascii_lowercase(), device.to_ascii_lowercase());
            if let Some(cached) = self.cache.get(&key) {
                return cached.clone();
            }
            if !self.loaded {
                self.loaded = true;
                for rel in ["usr/share/hwdata/pci.ids", "usr/share/misc/pci.ids"] {
                    if let Ok(text) = fs::read_to_string(root.join(rel)) {
                        self.raw = Some(text);
                        break;
                    }
                }
            }
            let found = self
                .raw
                .as_deref()
                .and_then(|text| lookup_in(text, &key.0, &key.1));
            self.cache.insert(key, found.clone());
            found
        }
    }
}

fn parse_uevent(device_dir: &Path) -> io::Result<HashMap<String, String>> {
    let mut map = HashMap::new();
    let text = match read_bounded(&device_dir.join("uevent")) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(map),
        Err(e) => return Err(e),
    };
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            map.insert(k.trim().to_owned(), v.trim().to_owned());
        }
    }
    Ok(map)
}

fn check_device_accessible(device_dir: &Path) -> io::Result<bool> {
    match fs::metadata(device_dir) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Positive AMD discrete VRAM vendor check.
/// Kernels <= 6.7 expose `mem_info_vram_vendor` unconditionally and print `unknown`
/// on APUs; only a real non-`unknown` vendor string classifies discrete GDDR/HBM.
fn is_positive_vram_vendor(raw: Option<&str>) -> bool {
    raw.map(str::trim)
        .is_some_and(|s| !s.is_empty() && !s.eq_ignore_ascii_case("unknown"))
}

fn read_driver_name(
    device_dir: &Path,
    uevent: &HashMap<String, String>,
) -> io::Result<Option<String>> {
    match fs::read_link(device_dir.join("driver")) {
        Ok(target) => {
            if let Some(name) = target.file_name().and_then(|s| s.to_str()) {
                return Ok(Some(name.to_owned()));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    Ok(uevent.get("DRIVER").cloned())
}

fn parse_hex_id(raw: &str) -> Option<String> {
    let s = raw.trim().to_ascii_lowercase();
    let hex = s.strip_prefix("0x").unwrap_or(&s);
    if hex.len() == 4 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        Some(hex.to_owned())
    } else {
        None
    }
}

fn vendor_from_pci(vendor_hex: &str) -> (Vendor, &'static str) {
    match vendor_hex {
        "10de" => (Vendor::Nvidia, "NVIDIA"),
        "1002" => (Vendor::Amd, "AMD"),
        "8086" => (Vendor::Intel, "Intel"),
        _ => (Vendor::Other, "PCI"),
    }
}

fn read_compatible_checked(path: &Path) -> io::Result<Vec<String>> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut buf = Vec::new();
    file.take(MAX_SYSFS_READ as u64).read_to_end(&mut buf)?;
    Ok(buf
        .split(|&b| b == 0 || b == b'\n' || b == b'\r')
        .filter_map(|part| {
            let s = String::from_utf8_lossy(part).trim().to_owned();
            (!s.is_empty()).then_some(s)
        })
        .collect())
}

fn is_numeric_card(name: &str) -> bool {
    name.strip_prefix("card")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn read_pci_addr(
    device_dir: &Path,
    uevent: &HashMap<String, String>,
) -> io::Result<Option<String>> {
    match fs::canonicalize(device_dir) {
        Ok(canon) => {
            if let Some(name) = canon.file_name().and_then(|s| s.to_str())
                && let Some(norm) = nvidia::normalize_pci_addr(name)
            {
                return Ok(Some(norm));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    Ok(uevent
        .get("PCI_SLOT_NAME")
        .and_then(|s| nvidia::normalize_pci_addr(s)))
}

fn runtime_suspended(root: &Path, device_dir: &Path, pci_addr: &str) -> bool {
    let local = read_trimmed(&device_dir.join("power/runtime_status"));
    if let Some(st) = local {
        return st == "suspended";
    }
    let bus = read_trimmed(
        &root
            .join("sys/bus/pci/devices")
            .join(pci_addr)
            .join("power/runtime_status"),
    );
    bus.as_deref() == Some("suspended")
}

fn unique_thermal_temp(root: &Path, wanted_types: &[&str]) -> Option<f64> {
    let thermal_dir = root.join("sys/class/thermal");
    let entries = fs::read_dir(&thermal_dir).ok()?;
    let mut matches: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("thermal_zone") {
            continue;
        }
        let path = entry.path();
        if let Some(t) = read_trimmed(&path.join("type"))
            && wanted_types.contains(&t.as_str())
        {
            matches.push(path);
        }
    }
    if matches.len() != 1 {
        return None;
    }
    let milli = read_i64(&matches[0].join("temp"))?;
    #[allow(clippy::cast_precision_loss)]
    let celsius = (milli as f64) / 1000.0;
    ((-50.0..=200.0).contains(&celsius)).then(|| round1(celsius))
}

#[derive(Clone, Debug)]
enum DeviceKind {
    Pci {
        card_dir: PathBuf,
        device_dir: PathBuf,
        pci_addr: String,
        driver: String,
        vendor: Vendor,
        kind: GpuKind,
        mem: MemKind,
    },
    Mali {
        devfreq_dir: PathBuf,
        driver: String,
    },
    Jetson {
        load_path: PathBuf,
    },
}

#[derive(Clone, Debug)]
struct DiscoveredGpu {
    id: String,
    model: String,
    dev: DeviceKind,
}

#[derive(Default)]
pub struct LinuxCollector {
    root: PathBuf,
    pci_ids: pci_ids::Table,
    inventory: Option<(u64, Vec<DiscoveredGpu>)>,
    rc6_prev: HashMap<String, (u64, u64)>,
}

impl LinuxCollector {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            pci_ids: pci_ids::Table::default(),
            inventory: None,
            rc6_prev: HashMap::new(),
        }
    }

    pub fn invalidate_inventory(&mut self) {
        self.inventory = None;
    }

    fn ensure_inventory(&mut self, now_ms: u64) -> io::Result<&[DiscoveredGpu]> {
        let expired = self
            .inventory
            .as_ref()
            .is_none_or(|(at, _)| now_ms.saturating_sub(*at) >= INVENTORY_TTL_MS);
        if expired {
            let discovered = self.discover_all()?;
            self.inventory = Some((now_ms, discovered));
        }
        Ok(&self.inventory.as_ref().expect("just populated").1)
    }

    /// True if at least one non-suspended NVIDIA PCI card exists in inventory.
    pub fn has_active_nvidia(&mut self, now_ms: u64) -> bool {
        let root = self.root.clone();
        let Ok(inv) = self.ensure_inventory(now_ms) else {
            return false;
        };
        inv.iter().any(|g| match &g.dev {
            DeviceKind::Pci {
                device_dir,
                pci_addr,
                driver,
                ..
            } if driver == "nvidia" => !runtime_suspended(&root, device_dir, pci_addr),
            _ => false,
        })
    }

    fn discover_all(&mut self) -> io::Result<Vec<DiscoveredGpu>> {
        let mut out = Vec::new();
        let mut seen_pci: HashSet<String> = HashSet::new();

        // 1. DRM PCI cards.
        let drm_dir = self.root.join("sys/class/drm");
        match fs::read_dir(&drm_dir) {
            Ok(entries) => {
                let mut cards: Vec<(String, PathBuf)> = Vec::new();
                for entry in entries {
                    let entry = entry?;
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if is_numeric_card(&name) {
                        cards.push((name, entry.path()));
                    }
                }
                cards.sort_by(|a, b| a.0.cmp(&b.0));

                for (_, card_dir) in cards {
                    let device_dir = card_dir.join("device");
                    if !check_device_accessible(&device_dir)? {
                        continue;
                    }
                    let uevent = parse_uevent(&device_dir)?;
                    let Some(driver) = read_driver_name(&device_dir, &uevent)? else {
                        continue;
                    };
                    if !ALLOWED_DRM_DRIVERS.contains(&driver.as_str()) {
                        continue;
                    }
                    let Some(pci_addr) = read_pci_addr(&device_dir, &uevent)? else {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "missing or invalid PCI address for {driver} card {}",
                                card_dir.display()
                            ),
                        ));
                    };
                    if !seen_pci.insert(pci_addr.clone()) {
                        continue;
                    }
                    let vendor_hex = read_optional_trimmed(&device_dir.join("vendor"))?
                        .and_then(|s| parse_hex_id(&s))
                        .or_else(|| {
                            uevent
                                .get("PCI_ID")
                                .and_then(|s| s.split_once(':'))
                                .and_then(|(v, _)| parse_hex_id(v))
                        });
                    let device_hex = read_optional_trimmed(&device_dir.join("device"))?
                        .and_then(|s| parse_hex_id(&s))
                        .or_else(|| {
                            uevent
                                .get("PCI_ID")
                                .and_then(|s| s.split_once(':'))
                                .and_then(|(_, d)| parse_hex_id(d))
                        });
                    let (Some(vendor_hex), Some(device_hex)) = (vendor_hex, device_hex) else {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "missing or invalid PCI vendor/device ID for {driver} card {pci_addr}"
                            ),
                        ));
                    };

                    let id = gpu_id("pci", &format!("{pci_addr}\0{vendor_hex}:{device_hex}"));
                    let (vendor, vendor_label) = vendor_from_pci(&vendor_hex);
                    let model = self
                        .pci_ids
                        .lookup(&self.root, &vendor_hex, &device_hex)
                        .unwrap_or_else(|| {
                            format!("{vendor_label} GPU ({vendor_hex}:{device_hex})")
                        });

                    let (kind, mem) = match driver.as_str() {
                        "i915" | "xe" => {
                            if pci_addr == "0000:00:02.0" {
                                (GpuKind::Integrated, MemKind::Shared)
                            } else {
                                (GpuKind::Discrete, MemKind::Unknown)
                            }
                        }
                        "amdgpu" => {
                            // Positive discrete classification: kernels <= 6.7 print `unknown`
                            // for APUs, so only a non-`unknown` vendor string marks dedicated VRAM.
                            let vram_vendor =
                                read_optional_trimmed(&device_dir.join("mem_info_vram_vendor"))?;
                            if is_positive_vram_vendor(vram_vendor.as_deref()) {
                                (GpuKind::Discrete, MemKind::Dedicated)
                            } else {
                                (GpuKind::Unknown, MemKind::Unknown)
                            }
                        }
                        "nvidia" => (GpuKind::Discrete, MemKind::Dedicated),
                        _ => (GpuKind::Unknown, MemKind::Unknown),
                    };

                    out.push(DiscoveredGpu {
                        id,
                        model,
                        dev: DeviceKind::Pci {
                            card_dir,
                            device_dir,
                            pci_addr,
                            driver,
                            vendor,
                            kind,
                            mem,
                        },
                    });
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }

        // 2. SoC Mali devfreq GPUs.
        let devfreq_dir = self.root.join("sys/class/devfreq");
        match fs::read_dir(&devfreq_dir) {
            Ok(entries) => {
                let mut nodes: Vec<(String, PathBuf)> = Vec::new();
                for entry in entries {
                    let entry = entry?;
                    let name = entry.file_name().to_string_lossy().into_owned();
                    nodes.push((name, entry.path()));
                }
                nodes.sort_by(|a, b| a.0.cmp(&b.0));

                for (name, node_dir) in nodes {
                    let device_dir = node_dir.join("device");
                    if !check_device_accessible(&device_dir)? {
                        continue;
                    }
                    let uevent = parse_uevent(&device_dir)?;
                    let driver = read_driver_name(&device_dir, &uevent)?;
                    let compats = read_compatible_checked(&device_dir.join("of_node/compatible"))?;
                    let is_mali_compat = compats.iter().any(|c| c.starts_with("arm,mali-"));
                    let is_mali_driver = matches!(driver.as_deref(), Some("mali" | "panfrost"));
                    if !is_mali_compat && !is_mali_driver {
                        continue;
                    }
                    let first_compat = compats
                        .first()
                        .cloned()
                        .or_else(|| uevent.get("OF_COMPATIBLE_0").cloned())
                        .unwrap_or_else(|| driver.clone().unwrap_or_else(|| "mali".to_owned()));
                    let id = gpu_id("of", &format!("{name}\0{first_compat}"));
                    let model = read_trimmed(&device_dir.join("gpuinfo"))
                        .and_then(|s| s.split_whitespace().next().map(str::to_owned))
                        .unwrap_or_else(|| "Mali GPU".to_owned());
                    out.push(DiscoveredGpu {
                        id,
                        model,
                        dev: DeviceKind::Mali {
                            devfreq_dir: node_dir,
                            driver: driver.unwrap_or_else(|| "mali".to_owned()),
                        },
                    });
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }

        // 3. NVIDIA Jetson (fixture-only) — requires Tegra/NVIDIA device-tree evidence.
        let dt_compats = {
            let p1 = read_compatible_checked(&self.root.join("proc/device-tree/compatible"))?;
            if p1.is_empty() {
                read_compatible_checked(&self.root.join("sys/firmware/devicetree/base/compatible"))?
            } else {
                p1
            }
        };
        let has_tegra_dt = dt_compats
            .iter()
            .any(|c| c.contains("tegra") || c.starts_with("nvidia,p"));
        if has_tegra_dt {
            let mut load_path = None;
            for candidate in [
                self.root.join("sys/devices/gpu.0/load"),
                self.root.join("sys/devices/platform/gpu.0/load"),
            ] {
                match fs::metadata(&candidate) {
                    Ok(meta) if meta.is_file() => {
                        load_path = Some(candidate);
                        break;
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
            if let Some(load_path) = load_path {
                let compat = dt_compats
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "nvidia,tegra".to_owned());
                let id = gpu_id("of", &format!("gpu.0\0{compat}"));
                let model = read_trimmed(&self.root.join("proc/device-tree/model"))
                    .unwrap_or_else(|| "NVIDIA Tegra GPU".to_owned());
                out.push(DiscoveredGpu {
                    id,
                    model,
                    dev: DeviceKind::Jetson { load_path },
                });
            }
        }

        Ok(out)
    }

    pub fn sample_at(
        &mut self,
        now_ms: u64,
        nvidia_readings: Option<&HashMap<String, nvidia::Reading>>,
    ) -> io::Result<Vec<Gpu>> {
        let inv = self.ensure_inventory(now_ms)?.to_vec();
        let mut results: BTreeMap<String, Gpu> = BTreeMap::new();
        let mut device_vanished = false;

        for item in &inv {
            let (gpu, vanished) = match &item.dev {
                DeviceKind::Mali {
                    devfreq_dir,
                    driver,
                } => self.sample_mali(item, devfreq_dir, driver),
                DeviceKind::Jetson { load_path } => self.sample_jetson(item, load_path),
                DeviceKind::Pci {
                    card_dir,
                    device_dir,
                    pci_addr,
                    driver,
                    vendor,
                    kind,
                    mem,
                } => match driver.as_str() {
                    "i915" => self.sample_i915(item, card_dir, *vendor, *kind, *mem, now_ms),
                    "xe" => self.sample_xe(item, device_dir, *vendor, *kind, *mem, now_ms),
                    "amdgpu" => {
                        self.sample_amdgpu(item, device_dir, pci_addr, *vendor, *kind, *mem)
                    }
                    "nvidia" => self.sample_nvidia(
                        item,
                        device_dir,
                        pci_addr,
                        *vendor,
                        *kind,
                        *mem,
                        nvidia_readings,
                    ),
                    _ => continue,
                },
            };
            if vanished {
                device_vanished = true;
            }
            results.entry(gpu.id.clone()).or_insert(gpu);
        }

        if device_vanished {
            self.invalidate_inventory();
        }
        Ok(results.into_values().collect())
    }

    fn sample_mali(&self, item: &DiscoveredGpu, devfreq_dir: &Path, driver: &str) -> (Gpu, bool) {
        let load_path = devfreq_dir.join("load");
        let vanished = !devfreq_dir.exists();
        let util = read_trimmed(&load_path)
            .and_then(|s| parse_devfreq_load(&s))
            .map(|(pct, _)| pct)
            .filter(|&pct| pct <= 100)
            .map(|pct| pct as f64);
        let cur_mhz = read_u64(&devfreq_dir.join("cur_freq")).map(|hz| round1(hz as f64 / 1e6));
        let max_mhz = read_u64(&devfreq_dir.join("max_freq")).map(|hz| round1(hz as f64 / 1e6));
        let clock = (cur_mhz.is_some() || max_mhz.is_some()).then_some([cur_mhz, max_mhz]);
        let temp = unique_thermal_temp(&self.root, &["gpu-thermal"]);

        let mut gpu = Gpu {
            id: item.id.clone(),
            model: item.model.clone(),
            vendor: Vendor::Arm,
            drv: Some(driver.to_owned()),
            kind: GpuKind::Integrated,
            mem: MemKind::Shared,
            st: State::Unavailable,
            src: if util.is_some() {
                UtilSource::MaliDevfreq
            } else {
                UtilSource::None
            },
            util,
            awake: None,
            vram: None,
            shared: None,
            temp,
            power: None,
            clock,
        };
        gpu.st = gpu.compute_state(false);
        (gpu, vanished)
    }

    fn sample_i915(
        &mut self,
        item: &DiscoveredGpu,
        card_dir: &Path,
        vendor: Vendor,
        kind: GpuKind,
        mem: MemKind,
        now_ms: u64,
    ) -> (Gpu, bool) {
        let vanished = !card_dir.exists();
        let act = read_f64(&card_dir.join("gt/gt0/rps_act_freq_mhz"))
            .or_else(|| read_f64(&card_dir.join("gt_act_freq_mhz")));
        let max = read_f64(&card_dir.join("gt/gt0/rps_max_freq_mhz"))
            .or_else(|| read_f64(&card_dir.join("gt_max_freq_mhz")));
        let clock = (act.is_some() || max.is_some()).then_some([act, max]);

        let rc6_enabled = read_u64(&card_dir.join("gt/gt0/rc6_enable"))
            .or_else(|| read_u64(&card_dir.join("power/rc6_enable")))
            .is_none_or(|v| v != 0);
        let rc6_ms = if rc6_enabled {
            read_u64(&card_dir.join("gt/gt0/rc6_residency_ms"))
                .or_else(|| read_u64(&card_dir.join("power/rc6_residency_ms")))
        } else {
            None
        };
        let awake = rc6_ms.and_then(|curr| {
            let prev = self.rc6_prev.insert(item.id.clone(), (curr, now_ms));
            prev.and_then(|(prev_val, prev_at)| {
                compute_awake(prev_val, curr, now_ms.saturating_sub(prev_at))
            })
        });
        if rc6_ms.is_none() {
            self.rc6_prev.remove(&item.id);
        }

        let mut gpu = Gpu {
            id: item.id.clone(),
            model: item.model.clone(),
            vendor,
            drv: Some("i915".to_owned()),
            kind,
            mem,
            st: State::Unavailable,
            src: UtilSource::None,
            util: None,
            awake,
            vram: None,
            shared: None,
            temp: None,
            power: None,
            clock,
        };
        gpu.st = gpu.compute_state(false);
        (gpu, vanished)
    }

    fn sample_xe(
        &mut self,
        item: &DiscoveredGpu,
        device_dir: &Path,
        vendor: Vendor,
        kind: GpuKind,
        mem: MemKind,
        now_ms: u64,
    ) -> (Gpu, bool) {
        let vanished = !device_dir.exists();
        let act = read_f64(&device_dir.join("tile0/gt0/freq0/act_freq"));
        let max = read_f64(&device_dir.join("tile0/gt0/freq0/max_freq"));
        let clock = (act.is_some() || max.is_some()).then_some([act, max]);

        let idle_ms = read_u64(&device_dir.join("tile0/gt0/gtidle/idle_residency_ms"));
        let awake = idle_ms.and_then(|curr| {
            let prev = self.rc6_prev.insert(item.id.clone(), (curr, now_ms));
            prev.and_then(|(prev_val, prev_at)| {
                compute_awake(prev_val, curr, now_ms.saturating_sub(prev_at))
            })
        });
        if idle_ms.is_none() {
            self.rc6_prev.remove(&item.id);
        }

        let mut gpu = Gpu {
            id: item.id.clone(),
            model: item.model.clone(),
            vendor,
            drv: Some("xe".to_owned()),
            kind,
            mem,
            st: State::Unavailable,
            src: UtilSource::None,
            util: None,
            awake,
            vram: None,
            shared: None,
            temp: None,
            power: None,
            clock,
        };
        gpu.st = gpu.compute_state(false);
        (gpu, vanished)
    }

    fn sample_amdgpu(
        &self,
        item: &DiscoveredGpu,
        device_dir: &Path,
        pci_addr: &str,
        vendor: Vendor,
        kind: GpuKind,
        mem: MemKind,
    ) -> (Gpu, bool) {
        let vanished = !device_dir.exists();
        if kind == GpuKind::Discrete && runtime_suspended(&self.root, device_dir, pci_addr) {
            return (
                Gpu {
                    id: item.id.clone(),
                    model: item.model.clone(),
                    vendor,
                    drv: Some("amdgpu".to_owned()),
                    kind,
                    mem,
                    st: State::Asleep,
                    src: UtilSource::None,
                    util: None,
                    awake: None,
                    vram: None,
                    shared: None,
                    temp: None,
                    power: None,
                    clock: None,
                },
                vanished,
            );
        }

        let util =
            read_f64(&device_dir.join("gpu_busy_percent")).filter(|v| (0.0..=100.0).contains(v));
        let vram = if kind == GpuKind::Discrete && mem == MemKind::Dedicated {
            let used = read_u64(&device_dir.join("mem_info_vram_used"));
            let total = read_u64(&device_dir.join("mem_info_vram_total"));
            match (used, total) {
                (Some(u), Some(t)) if t > 0 && t <= MAX_SAFE_INT && u <= t => Some([u, t]),
                _ => None,
            }
        } else {
            None
        };

        let mut temp = None;
        let mut power = None;
        let mut clock = None;
        if let Ok(entries) = fs::read_dir(device_dir.join("hwmon")) {
            for entry in entries.flatten() {
                let hwmon = entry.path();
                if read_trimmed(&hwmon.join("name")).as_deref() != Some("amdgpu") {
                    continue;
                }
                temp = read_i64(&hwmon.join("temp1_input"))
                    .map(|m| round1(m as f64 / 1000.0))
                    .filter(|t| (-50.0..=200.0).contains(t));
                let draw = read_u64(&hwmon.join("power1_average"))
                    .or_else(|| read_u64(&hwmon.join("power1_input")))
                    .map(|uw| round1(uw as f64 / 1e6));
                let limit = read_u64(&hwmon.join("power1_cap"))
                    .map(|uw| round1(uw as f64 / 1e6))
                    .filter(|l| *l > 0.0);
                power = (draw.is_some() || limit.is_some()).then_some([draw, limit]);
                let freq = read_u64(&hwmon.join("freq1_input")).map(|hz| round1(hz as f64 / 1e6));
                clock = freq.map(|f| [Some(f), None]);
                break;
            }
        }

        let mut gpu = Gpu {
            id: item.id.clone(),
            model: item.model.clone(),
            vendor,
            drv: Some("amdgpu".to_owned()),
            kind,
            mem,
            st: State::Unavailable,
            src: if util.is_some() {
                UtilSource::Amdgpu
            } else {
                UtilSource::None
            },
            util,
            awake: None,
            vram,
            shared: None,
            temp,
            power,
            clock,
        };
        gpu.st = gpu.compute_state(false);
        (gpu, vanished)
    }

    #[allow(clippy::too_many_arguments)]
    fn sample_nvidia(
        &self,
        item: &DiscoveredGpu,
        device_dir: &Path,
        pci_addr: &str,
        vendor: Vendor,
        kind: GpuKind,
        mem: MemKind,
        nvidia_readings: Option<&HashMap<String, nvidia::Reading>>,
    ) -> (Gpu, bool) {
        let vanished = !device_dir.exists();
        if runtime_suspended(&self.root, device_dir, pci_addr) {
            return (
                Gpu {
                    id: item.id.clone(),
                    model: item.model.clone(),
                    vendor,
                    drv: Some("nvidia".to_owned()),
                    kind,
                    mem,
                    st: State::Asleep,
                    src: UtilSource::None,
                    util: None,
                    awake: None,
                    vram: None,
                    shared: None,
                    temp: None,
                    power: None,
                    clock: None,
                },
                vanished,
            );
        }

        if let Some(reading) = nvidia_readings.and_then(|m| m.get(pci_addr)) {
            let drv = reading
                .driver_version
                .as_ref()
                .map(|v| format!("nvidia {v}"))
                .or_else(|| Some("nvidia".to_owned()));
            let model = if !reading.name.is_empty() {
                reading.name.clone()
            } else {
                item.model.clone()
            };
            let mut gpu = Gpu {
                id: item.id.clone(),
                model,
                vendor,
                drv,
                kind,
                mem,
                st: State::Unavailable,
                src: if reading.util.is_some() {
                    UtilSource::NvidiaSmi
                } else {
                    UtilSource::None
                },
                util: reading.util,
                awake: None,
                vram: reading.vram,
                shared: None,
                temp: reading.temp,
                power: reading.power,
                clock: reading.clock,
            };
            gpu.st = gpu.compute_state(false);
            (gpu, vanished)
        } else {
            (
                Gpu {
                    id: item.id.clone(),
                    model: item.model.clone(),
                    vendor,
                    drv: Some("nvidia".to_owned()),
                    kind,
                    mem,
                    st: State::Unavailable,
                    src: UtilSource::None,
                    util: None,
                    awake: None,
                    vram: None,
                    shared: None,
                    temp: None,
                    power: None,
                    clock: None,
                },
                vanished,
            )
        }
    }

    fn sample_jetson(&self, item: &DiscoveredGpu, load_path: &Path) -> (Gpu, bool) {
        let vanished = !load_path.exists();
        let util = read_u64(load_path)
            .map(|raw| round1(raw as f64 / 10.0))
            .filter(|v| (0.0..=100.0).contains(v));
        let temp = unique_thermal_temp(&self.root, &["GPU-therm", "gpu-thermal"]);
        let mut gpu = Gpu {
            id: item.id.clone(),
            model: item.model.clone(),
            vendor: Vendor::Nvidia,
            drv: Some("tegra".to_owned()),
            kind: GpuKind::Integrated,
            mem: MemKind::Shared,
            st: State::Unavailable,
            src: if util.is_some() {
                UtilSource::TegraSysfs
            } else {
                UtilSource::None
            },
            util,
            awake: None,
            vram: None,
            shared: None,
            temp,
            power: None,
            clock: None,
        };
        gpu.st = gpu.compute_state(false);
        (gpu, vanished)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn fixture_dir(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/gpu")
            .join(name)
    }

    #[test]
    fn mali_reads_load_clock_and_temperature() {
        let mut c = LinuxCollector::new(fixture_dir("mali-rk3568"));
        let gpus = c.sample_at(1_000, None).unwrap();
        assert_eq!(gpus.len(), 1);
        let g = &gpus[0];
        assert_eq!(g.model, "Mali-G52");
        assert_eq!(g.vendor, Vendor::Arm);
        assert_eq!(g.drv.as_deref(), Some("mali"));
        assert_eq!(g.kind, GpuKind::Integrated);
        assert_eq!(g.mem, MemKind::Shared);
        assert_eq!(g.st, State::Ok);
        assert_eq!(g.src, UtilSource::MaliDevfreq);
        assert_eq!(g.util, Some(0.0));
        assert_eq!(g.clock, Some([Some(200.0), Some(800.0)]));
        assert_eq!(g.temp, Some(46.1));
        assert_eq!(g.vram, None);
    }

    #[test]
    fn npu_and_display_nodes_are_not_gpus() {
        let mut c = LinuxCollector::new(fixture_dir("mali-rk3568"));
        let gpus = c.sample_at(1_000, None).unwrap();
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0].model, "Mali-G52");
    }

    #[test]
    fn i915_reports_clock_and_awake_but_no_utilization() {
        let dir = tempfile::tempdir().unwrap();
        let src = fixture_dir("i915-raptorlake");
        copy_dir(&src, dir.path());

        let mut c = LinuxCollector::new(dir.path().to_path_buf());
        let first = c.sample_at(1_000, None).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].model, "Raptor Lake-P [UHD Graphics]");
        assert_eq!(first[0].vendor, Vendor::Intel);
        assert_eq!(first[0].kind, GpuKind::Integrated);
        assert_eq!(first[0].mem, MemKind::Shared);
        assert_eq!(first[0].st, State::Partial);
        assert_eq!(first[0].src, UtilSource::None);
        assert_eq!(first[0].util, None);
        assert_eq!(first[0].awake, None);
        assert_eq!(first[0].clock, Some([Some(0.0), Some(1400.0)]));

        // Advance rc6 by 1500 ms over 2000 ms -> 25.0% awake.
        fs::write(
            dir.path()
                .join("sys/class/drm/card1/gt/gt0/rc6_residency_ms"),
            "1265181\n",
        )
        .unwrap();
        let second = c.sample_at(3_000, None).unwrap();
        assert_eq!(second[0].awake, Some(25.0));
        assert_eq!(second[0].util, None);
    }

    #[test]
    fn awake_is_null_on_first_sample_reset_and_zero_interval() {
        assert_eq!(compute_awake(1000, 1000, 0), None);
        assert_eq!(compute_awake(1000, 900, 2000), None);
        assert_eq!(compute_awake(1000, 3000, 2000), Some(0.0));
        assert_eq!(compute_awake(1000, 1000, 2000), Some(100.0));
        assert_eq!(compute_awake(1000, 2000, 2000), Some(50.0));
        // Over-advance (e.g. 2023 ms over 2000 ms) clamps to 0.0.
        assert_eq!(compute_awake(1_263_681, 1_265_704, 2_000), Some(0.0));
    }

    #[test]
    fn amdgpu_reads_busy_vram_and_hwmon() {
        let mut c = LinuxCollector::new(fixture_dir("amdgpu-discrete"));
        let gpus = c.sample_at(1_000, None).unwrap();
        assert_eq!(gpus.len(), 1);
        let g = &gpus[0];
        assert_eq!(g.vendor, Vendor::Amd);
        assert_eq!(g.kind, GpuKind::Discrete);
        assert_eq!(g.mem, MemKind::Dedicated);
        assert_eq!(g.st, State::Ok);
        assert_eq!(g.src, UtilSource::Amdgpu);
        assert_eq!(g.util, Some(45.0));
        assert_eq!(g.vram, Some([5_368_709_120, 25_769_803_776]));
        assert_eq!(g.temp, Some(64.0));
        assert_eq!(g.power, Some([Some(182.5), Some(355.0)]));
        assert_eq!(g.clock, Some([Some(2310.0), None]));
    }

    #[test]
    fn amd_apu_memory_is_not_reported_as_vram() {
        let mut c = LinuxCollector::new(fixture_dir("amdgpu-apu"));
        let gpus = c.sample_at(1_000, None).unwrap();
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0].kind, GpuKind::Unknown);
        assert_eq!(gpus[0].mem, MemKind::Unknown);
        assert_eq!(gpus[0].util, Some(22.0));
        assert_eq!(gpus[0].vram, None);
    }

    #[test]
    fn unhandled_drm_drivers_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        for (i, drv) in ["simpledrm", "virtio_gpu", "ast", "rockchip-drm"]
            .iter()
            .enumerate()
        {
            let dev = dir.path().join(format!("sys/class/drm/card{i}/device"));
            fs::create_dir_all(&dev).unwrap();
            fs::write(
                dev.join("uevent"),
                format!("DRIVER={drv}\nPCI_SLOT_NAME=0000:00:0{i}.0\n"),
            )
            .unwrap();
            fs::write(dev.join("vendor"), "0x1af4\n").unwrap();
            fs::write(dev.join("device"), "0x1050\n").unwrap();
        }
        let mut c = LinuxCollector::new(dir.path().to_path_buf());
        assert!(c.sample_at(1_000, None).unwrap().is_empty());
    }

    #[test]
    fn missing_sysfs_is_an_empty_scan_and_unreadable_is_an_error() {
        let empty = tempfile::tempdir().unwrap();
        let mut c = LinuxCollector::new(empty.path().to_path_buf());
        assert!(c.sample_at(1_000, None).unwrap().is_empty());

        #[cfg(unix)]
        {
            let locked = tempfile::tempdir().unwrap();
            let drm = locked.path().join("sys/class/drm");
            fs::create_dir_all(&drm).unwrap();
            fs::set_permissions(&drm, fs::Permissions::from_mode(0o000)).unwrap();
            let mut c2 = LinuxCollector::new(locked.path().to_path_buf());
            let res = c2.sample_at(1_000, None);
            // Restore permissions before tempdir cleanup.
            let _ = fs::set_permissions(&drm, fs::Permissions::from_mode(0o755));
            assert!(res.is_err());

            // Self-referencing device symlink (ELOOP) must fail enumeration, not return empty.
            let eloop_dir = tempfile::tempdir().unwrap();
            let card = eloop_dir.path().join("sys/class/drm/card0");
            fs::create_dir_all(&card).unwrap();
            std::os::unix::fs::symlink(card.join("device"), card.join("device")).unwrap();
            let mut c3 = LinuxCollector::new(eloop_dir.path().to_path_buf());
            assert!(c3.sample_at(1_000, None).is_err());

            // Unreadable required identity file (`device/vendor` ELOOP without PCI_ID)
            // must also propagate an error rather than dropping the card to an empty scan.
            let vendor_eloop = tempfile::tempdir().unwrap();
            let vdev = vendor_eloop.path().join("sys/class/drm/card0/device");
            fs::create_dir_all(&vdev).unwrap();
            fs::write(
                vdev.join("uevent"),
                "DRIVER=i915\nPCI_SLOT_NAME=0000:00:02.0\n",
            )
            .unwrap();
            fs::write(vdev.join("device"), "0xa7a8\n").unwrap();
            std::os::unix::fs::symlink(vdev.join("vendor"), vdev.join("vendor")).unwrap();
            let mut c4 = LinuxCollector::new(vendor_eloop.path().to_path_buf());
            assert!(c4.sample_at(1_000, None).is_err());

            // Unreadable `of_node/compatible` ELOOP on a devfreq node must propagate an error.
            let of_eloop = tempfile::tempdir().unwrap();
            let of_dir = of_eloop
                .path()
                .join("sys/class/devfreq/fde60000.gpu/device/of_node");
            fs::create_dir_all(&of_dir).unwrap();
            std::os::unix::fs::symlink(of_dir.join("compatible"), of_dir.join("compatible"))
                .unwrap();
            let mut c5 = LinuxCollector::new(of_eloop.path().to_path_buf());
            assert!(c5.sample_at(1_000, None).is_err());

            // Corrupt/unparseable vendor ID on a recognized DRM card (without PCI_ID fallback)
            // must fail discovery rather than emitting a false empty scan.
            let invalid_vendor = tempfile::tempdir().unwrap();
            let idev = invalid_vendor.path().join("sys/class/drm/card0/device");
            fs::create_dir_all(&idev).unwrap();
            fs::write(
                idev.join("uevent"),
                "DRIVER=nvidia\nPCI_SLOT_NAME=0000:01:00.0\n",
            )
            .unwrap();
            fs::write(idev.join("vendor"), "invalid\n").unwrap();
            fs::write(idev.join("device"), "0x2684\n").unwrap();
            let mut c6 = LinuxCollector::new(invalid_vendor.path().to_path_buf());
            assert!(c6.sample_at(1_000, None).is_err());
        }
    }

    #[test]
    fn pci_ids_lookup_falls_back_to_numeric_label() {
        let mut c = LinuxCollector::new(fixture_dir("i915-jasperlake"));
        let gpus = c.sample_at(1_000, None).unwrap();
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0].model, "Intel GPU (8086:4e71)");

        let table = "8086  Intel Corporation\n\t4e71  JasperLake [UHD Graphics]\n";
        assert_eq!(
            pci_ids::lookup_in(table, "8086", "4e71").as_deref(),
            Some("JasperLake [UHD Graphics]")
        );
        assert_eq!(pci_ids::lookup_in(table, "8086", "ffff"), None);
    }

    #[test]
    fn xe_and_jetson_fixtures_parse() {
        let mut xe = LinuxCollector::new(fixture_dir("xe"));
        let g1 = xe.sample_at(1_000, None).unwrap();
        assert_eq!(g1.len(), 1);
        assert_eq!(g1[0].drv.as_deref(), Some("xe"));
        assert_eq!(g1[0].clock, Some([Some(450.0), Some(2250.0)]));
        assert_eq!(g1[0].awake, None);

        let mut jetson = LinuxCollector::new(fixture_dir("jetson"));
        let g2 = jetson.sample_at(1_000, None).unwrap();
        assert_eq!(g2.len(), 1);
        assert_eq!(g2[0].util, Some(34.5));
        assert_eq!(g2[0].src, UtilSource::TegraSysfs);
        assert_eq!(g2[0].temp, Some(51.2));
    }

    fn copy_dir(src: &Path, dst: &Path) {
        for entry in fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let ty = entry.file_type().unwrap();
            let to = dst.join(entry.file_name());
            if ty.is_dir() {
                fs::create_dir_all(&to).unwrap();
                copy_dir(&entry.path(), &to);
            } else {
                fs::copy(entry.path(), to).unwrap();
            }
        }
    }
}
