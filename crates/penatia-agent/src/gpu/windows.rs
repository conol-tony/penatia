//! Windows DXGI + PDH GPU collector.
//!
//! **Status: unverified / fixture-only** — TONY-WIN-MINIPC was unreachable during
//! planning and implementation. Pure PDH instance-name parsing, aggregation, and
//! adapter identity/merge logic compile and are tested on every platform;
//! DXGI/PDH FFI lives under `#[cfg(windows)]`.

use std::collections::HashMap;

use penatia_plugin_host_monitor::gpu::{
    Gpu, GpuKind, MAX_SAFE_INT, MemKind, State, UtilSource, Vendor,
};

use super::{gpu_id, nvidia};

/// 64-bit Windows LUID (`high`, `low`) formatted as `(u32, u32)`.
pub type Luid = (u32, u32);

/// PDH sample statuses representing valid data (`PDH_CSTATUS_VALID_DATA = 0`,
/// `PDH_CSTATUS_NEW_DATA = 1`).
pub const fn is_pdh_sample_ok(cstatus: u32) -> bool {
    cstatus == 0 || cstatus == 1
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DxgiAdapter {
    pub luid: Luid,
    pub description: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub subsys_id: u32,
    pub revision: u32,
    pub dedicated_video_memory: u64,
    pub vendor: Vendor,
    pub kind: GpuKind,
    pub mem: MemKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineInstance {
    pub luid: Luid,
    pub engine_type: String,
}

fn parse_hex_u32(s: &str) -> Option<u32> {
    let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))?;
    u32::from_str_radix(hex, 16).ok()
}

/// Parse a PDH `\GPU Engine(*)\Utilization Percentage` instance name such as
/// `pid_1234_luid_0x00000000_0x00012345_phys_0_eng_0_engtype_3D`.
pub fn parse_engine_instance(instance: &str) -> Option<EngineInstance> {
    let (_, after_luid) = instance.split_once("luid_")?;
    let mut parts = after_luid.split('_');
    let high = parse_hex_u32(parts.next()?)?;
    let low = parse_hex_u32(parts.next()?)?;
    let (_, eng_type) = after_luid.split_once("_engtype_")?;
    let eng_type = eng_type.trim();
    if eng_type.is_empty() {
        return None;
    }
    Some(EngineInstance {
        luid: (high, low),
        engine_type: eng_type.to_owned(),
    })
}

/// Parse a PDH `\GPU Adapter Memory(*)\Dedicated Usage` instance name such as
/// `luid_0x00000000_0x00012345_phys_0`.
pub fn parse_memory_instance(instance: &str) -> Option<Luid> {
    let (_, after_luid) = instance.split_once("luid_")?;
    let mut parts = after_luid.split('_');
    let high = parse_hex_u32(parts.next()?)?;
    let low = parse_hex_u32(parts.next()?)?;
    Some((high, low))
}

/// Classify a DXGI adapter conservatively without mistaking AMD APU UMA reservations
/// for dedicated VRAM.
pub fn classify_dxgi_adapter(
    vendor_id: u32,
    dedicated_video_memory: u64,
) -> (Vendor, GpuKind, MemKind) {
    let vendor = match vendor_id {
        0x10de => Vendor::Nvidia,
        0x1002 => Vendor::Amd,
        0x8086 => Vendor::Intel,
        _ => Vendor::Other,
    };
    if vendor == Vendor::Nvidia && dedicated_video_memory > 0 {
        (vendor, GpuKind::Discrete, MemKind::Dedicated)
    } else if vendor == Vendor::Intel && dedicated_video_memory == 0 {
        (vendor, GpuKind::Integrated, MemKind::Shared)
    } else {
        (vendor, GpuKind::Unknown, MemKind::Unknown)
    }
}

/// Verified association between a `nvidia-smi` PCI address and a DXGI adapter,
/// learned strictly from a unique full-query `vendor:device` match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CachedPciLink {
    pub luid: Luid,
    pub vendor_id: u32,
    pub device_id: u32,
}

/// Merge DXGI adapters with optional `nvidia-smi` and PDH readings using a
/// verified PCI-address-to-LUID cache learned strictly from full-query matches.
///
/// Every Windows adapter keeps ONE stable DXGI-derived `win` identity ordered by
/// `(vendor:device:subsys:rev, luid)`, regardless of whether `nvidia-smi` worked,
/// failed, timed out, returned partial rows, or used a reduced query.
///
/// An `nvidia-smi` row is joined to a DXGI adapter ONLY when the hardware match is
/// verified without guessing:
/// 1. Full query (`pci_vendor_device` present) where exactly one NVIDIA DXGI adapter
///    and one `nvidia-smi` row share that `(vendor_id, device_id)` — records/updates
///    the verified `(pci_addr -> luid, vendor_id, device_id)` cache entry; OR
/// 2. Reduced query (`pci_vendor_device` absent) matching an existing verified cache
///    entry whose LUID and `(vendor_id, device_id)` are still present in DXGI.
///
/// Reduced rows never populate the cache, never match by cardinality or model name,
/// and ambiguous or unverified rows remain unjoined so each adapter retains its
/// accurate per-LUID DXGI/PDH readings.
pub fn merge_windows_adapters_with_cache(
    adapters: &[DxgiAdapter],
    nv_map: &HashMap<String, nvidia::Reading>,
    pdh_util: &HashMap<Luid, f64>,
    pdh_mem: &HashMap<Luid, u64>,
    pci_cache: &mut HashMap<String, CachedPciLink>,
) -> Vec<Gpu> {
    let mut sorted: Vec<&DxgiAdapter> = adapters.iter().collect();
    sorted.sort_by(|a, b| {
        (a.vendor_id, a.device_id, a.subsys_id, a.revision, a.luid).cmp(&(
            b.vendor_id,
            b.device_id,
            b.subsys_id,
            b.revision,
            b.luid,
        ))
    });

    let nv_adapters: Vec<&DxgiAdapter> = sorted
        .iter()
        .copied()
        .filter(|a| a.vendor == Vendor::Nvidia)
        .collect();
    let active_nv: HashMap<Luid, (u32, u32)> = nv_adapters
        .iter()
        .map(|a| (a.luid, (a.vendor_id, a.device_id)))
        .collect();
    // Discard any cached entry whose LUID disappeared or changed hardware IDs.
    pci_cache
        .retain(|_, link| active_nv.get(&link.luid) == Some(&(link.vendor_id, link.device_id)));

    let mut dxgi_vd_counts: HashMap<String, usize> = HashMap::new();
    for a in &nv_adapters {
        *dxgi_vd_counts
            .entry(format!("{:04x}:{:04x}", a.vendor_id, a.device_id))
            .or_insert(0) += 1;
    }

    let mut nv_rows: Vec<&nvidia::Reading> = nv_map.values().collect();
    nv_rows.sort_by(|a, b| a.pci_addr.cmp(&b.pci_addr));

    let mut row_vd_counts: HashMap<&str, usize> = HashMap::new();
    for r in &nv_rows {
        if let Some(vd) = r.pci_vendor_device.as_deref() {
            *row_vd_counts.entry(vd).or_insert(0) += 1;
        }
    }

    let mut matched_by_luid: HashMap<Luid, &nvidia::Reading> = HashMap::new();

    // Pass 1: resolve all verified current rows (those with a parsed `vendor:device`)
    // FIRST, invalidating stale cache entries in both directions before any unverified
    // or `[N/A]`-device-ID row can consult `pci_cache`.
    for r in &nv_rows {
        let Some(vd) = r.pci_vendor_device.as_deref() else {
            continue;
        };
        if dxgi_vd_counts.get(vd).copied() == Some(1)
            && row_vd_counts.get(vd).copied() == Some(1)
            && let Some(a) = nv_adapters
                .iter()
                .find(|a| format!("{:04x}:{:04x}", a.vendor_id, a.device_id) == vd)
            && !matched_by_luid.contains_key(&a.luid)
        {
            // Invalidate stale links in both directions: remove any other PCI address
            // previously bound to this LUID, and replace any old entry for `r.pci_addr`.
            pci_cache.retain(|addr, link| addr != &r.pci_addr && link.luid != a.luid);
            pci_cache.insert(
                r.pci_addr.clone(),
                CachedPciLink {
                    luid: a.luid,
                    vendor_id: a.vendor_id,
                    device_id: a.device_id,
                },
            );
            matched_by_luid.insert(a.luid, r);
        } else if let Some(cached) = pci_cache.get(&r.pci_addr) {
            // Contradictory vendor:device for a cached PCI address -> discard.
            let cached_vd = format!("{:04x}:{:04x}", cached.vendor_id, cached.device_id);
            if cached_vd != vd {
                pci_cache.remove(&r.pci_addr);
            }
        }
    }

    // Pass 2: apply cached verified links ONLY to remaining rows whose `vendor:device`
    // was omitted (reduced query) or `[N/A]` and whose cached LUID is still unmatched.
    for r in &nv_rows {
        if r.pci_vendor_device.is_some() {
            continue;
        }
        if let Some(&cached) = pci_cache.get(&r.pci_addr)
            && active_nv.get(&cached.luid) == Some(&(cached.vendor_id, cached.device_id))
            && !matched_by_luid.contains_key(&cached.luid)
        {
            matched_by_luid.insert(cached.luid, r);
        }
    }

    let mut by_sig: HashMap<String, usize> = HashMap::new();
    let mut out = Vec::with_capacity(sorted.len());

    for a in sorted {
        let sig = format!(
            "{:04x}:{:04x}:{:08x}:{:02x}",
            a.vendor_id, a.device_id, a.subsys_id, a.revision
        );
        let ord = *by_sig
            .entry(sig.clone())
            .and_modify(|n| *n += 1)
            .or_insert(0);
        let id = gpu_id("win", &format!("{sig}\0{ord}"));

        if let Some(r) = matched_by_luid.get(&a.luid).copied() {
            let mut g = Gpu {
                id,
                model: if !r.name.is_empty() {
                    r.name.clone()
                } else if !a.description.is_empty() {
                    a.description.clone()
                } else {
                    "NVIDIA GPU".into()
                },
                vendor: Vendor::Nvidia,
                drv: r
                    .driver_version
                    .as_ref()
                    .map(|v| format!("nvidia {v}"))
                    .or_else(|| Some("nvidia".into())),
                kind: GpuKind::Discrete,
                mem: MemKind::Dedicated,
                st: State::Unavailable,
                src: if r.util.is_some() {
                    UtilSource::NvidiaSmi
                } else {
                    UtilSource::None
                },
                util: r.util,
                awake: None,
                vram: r.vram,
                shared: None,
                temp: r.temp,
                power: r.power,
                clock: r.clock,
            };
            g.st = g.compute_state(false);
            out.push(g);
            continue;
        }

        let util = pdh_util.get(&a.luid).copied();
        let vram = if a.kind == GpuKind::Discrete && a.dedicated_video_memory > 0 {
            pdh_mem
                .get(&a.luid)
                .copied()
                .filter(|u| {
                    *u <= a.dedicated_video_memory && a.dedicated_video_memory <= MAX_SAFE_INT
                })
                .map(|u| [u, a.dedicated_video_memory])
        } else {
            None
        };
        let mut g = Gpu {
            id,
            model: if a.description.is_empty() {
                "Windows GPU".into()
            } else {
                a.description.clone()
            },
            vendor: a.vendor,
            drv: Some("dxgi".into()),
            kind: a.kind,
            mem: a.mem,
            st: State::Unavailable,
            src: if util.is_some() {
                UtilSource::PdhEngine
            } else {
                UtilSource::None
            },
            util,
            awake: None,
            vram,
            shared: None,
            temp: None,
            power: None,
            clock: None,
        };
        g.st = g.compute_state(false);
        out.push(g);
    }

    out
}

/// Stateless convenience wrapper for [`merge_windows_adapters_with_cache`].
pub fn merge_windows_adapters(
    adapters: &[DxgiAdapter],
    nv_map: &HashMap<String, nvidia::Reading>,
    pdh_util: &HashMap<Luid, f64>,
    pdh_mem: &HashMap<Luid, u64>,
) -> Vec<Gpu> {
    let mut cache = HashMap::new();
    merge_windows_adapters_with_cache(adapters, nv_map, pdh_util, pdh_mem, &mut cache)
}

/// Stateful aggregator enforcing the PDH two-collection rule for rate counters.
#[derive(Default)]
pub struct PdhAggregator {
    collections: u64,
}

impl PdhAggregator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Aggregate one PDH collection of `(instance_name, utilization_percent)` samples.
    ///
    /// - Requires at least two successful collections before reporting a rate.
    /// - Sums per engine type per LUID, then takes the busiest engine type per LUID.
    /// - Rejects any engine-type sum above `100.5` or below `0.0` (or non-finite).
    /// - Clamps values in `(100.0, 100.5]` to `100.0`.
    pub fn collect_engine(&mut self, samples: &[(&str, f64)]) -> HashMap<Luid, f64> {
        self.collections = self.collections.saturating_add(1);
        if self.collections < 2 {
            return HashMap::new();
        }
        let mut by_luid_type: HashMap<(Luid, String), f64> = HashMap::new();
        let mut invalid_luid_type: HashMap<(Luid, String), bool> = HashMap::new();

        for (instance, value) in samples {
            let Some(parsed) = parse_engine_instance(instance) else {
                continue;
            };
            let key = (parsed.luid, parsed.engine_type);
            if !value.is_finite() || *value < 0.0 || *value > 100.5 {
                invalid_luid_type.insert(key, true);
                continue;
            }
            *by_luid_type.entry(key).or_insert(0.0) += *value;
        }

        let mut best_by_luid: HashMap<Luid, f64> = HashMap::new();
        for ((luid, eng_type), total) in by_luid_type {
            if invalid_luid_type
                .get(&(luid, eng_type))
                .copied()
                .unwrap_or(false)
            {
                continue;
            }
            if !total.is_finite() || !(0.0..=100.5).contains(&total) {
                continue;
            }
            let clamped = total.min(100.0);
            best_by_luid
                .entry(luid)
                .and_modify(|cur| {
                    if clamped > *cur {
                        *cur = clamped;
                    }
                })
                .or_insert(clamped);
        }
        best_by_luid
    }
}

/// Parse text lines of `instance=value` used in synthetic PDH fixtures.
#[cfg(test)]
pub fn parse_fixture_lines(text: &str) -> Vec<(&str, f64)> {
    text.lines()
        .filter_map(|line| {
            let (k, v) = line.trim().split_once('=')?;
            let val = v.trim().parse::<f64>().ok()?;
            Some((k.trim(), val))
        })
        .collect()
}

#[cfg(windows)]
#[allow(unsafe_code)]
pub mod ffi {
    //! Unverified Windows DXGI + PDH FFI bindings.
    //!
    //! Runs only once `feat/windows-agent` is merged; no PowerShell, no console
    //! window, and no elevation.

    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::mem::{align_of, size_of};
    use std::ptr;

    use penatia_plugin_host_monitor::gpu::MAX_SAFE_INT;
    use windows_sys::Win32::Foundation::{ERROR_SUCCESS, LUID, S_OK};
    use windows_sys::Win32::System::Performance::{
        PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA,
        PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
        PdhOpenQueryW,
    };

    use super::{
        DxgiAdapter, Luid, PdhAggregator, classify_dxgi_adapter, is_pdh_sample_ok,
        parse_memory_instance,
    };

    const DXGI_ADAPTER_FLAG_REMOTE: u32 = 1;
    const DXGI_ADAPTER_FLAG_SOFTWARE: u32 = 2;
    const DXGI_ERROR_NOT_FOUND: i32 = 0x887A_0002u32 as i32;

    #[repr(C)]
    #[allow(non_snake_case)]
    struct DXGI_ADAPTER_DESC1 {
        Description: [u16; 128],
        VendorId: u32,
        DeviceId: u32,
        SubSysId: u32,
        Revision: u32,
        DedicatedVideoMemory: usize,
        DedicatedSystemMemory: usize,
        SharedSystemMemory: usize,
        AdapterLuid: LUID,
        Flags: u32,
    }

    #[link(name = "dxgi")]
    unsafe extern "system" {
        fn CreateDXGIFactory1(
            riid: *const windows_sys::core::GUID,
            pp_factory: *mut *mut c_void,
        ) -> i32;
    }

    // IID_IDXGIFactory1: {770aae78-f26f-4dba-a829-253c83d1b387}
    const IID_IDXGIFACTORY1: windows_sys::core::GUID = windows_sys::core::GUID {
        data1: 0x770a_ae78,
        data2: 0xf26f,
        data3: 0x4dba,
        data4: [0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87],
    };

    fn utf16_to_string(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len]).trim().to_owned()
    }

    fn wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn enumerate_dxgi() -> Result<Vec<DxgiAdapter>, String> {
        let mut factory: *mut c_void = ptr::null_mut();
        // SAFETY: `CreateDXGIFactory1` initializes `factory` with an AddRef'd
        // `IDXGIFactory1` COM interface pointer on `S_OK`.
        let hr = unsafe { CreateDXGIFactory1(&IID_IDXGIFACTORY1, &mut factory) };
        if hr != S_OK || factory.is_null() {
            return Err(format!("CreateDXGIFactory1 failed (0x{:08x})", hr as u32));
        }

        let mut adapters = Vec::new();
        // SAFETY: `factory` is a non-null COM object pointer whose first word is its vtable pointer.
        let factory_vtbl = unsafe { *(factory as *const *const *const c_void) };
        type EnumAdapters1Fn = unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32;
        type ReleaseFn = unsafe extern "system" fn(*mut c_void) -> u32;
        type GetDesc1Fn = unsafe extern "system" fn(*mut c_void, *mut DXGI_ADAPTER_DESC1) -> i32;

        // SAFETY: Standard Windows COM vtable layout for IDXGIFactory1:
        // slot 2 is `IUnknown::Release`, slot 12 is `IDXGIFactory1::EnumAdapters1`.
        let enum_adapters1: EnumAdapters1Fn = unsafe { std::mem::transmute(*factory_vtbl.add(12)) };
        // SAFETY: Slot 2 of any COM interface vtable is `IUnknown::Release`.
        let factory_release: ReleaseFn = unsafe { std::mem::transmute(*factory_vtbl.add(2)) };

        let mut idx = 0u32;
        let mut enum_error: Option<String> = None;
        loop {
            let mut adapter: *mut c_void = ptr::null_mut();
            // SAFETY: `factory` is a valid IDXGIFactory1 pointer; `adapter` receives an AddRef'd IDXGIAdapter1.
            let hr = unsafe { enum_adapters1(factory, idx, &mut adapter) };
            if hr == DXGI_ERROR_NOT_FOUND {
                break;
            }
            if hr != S_OK || adapter.is_null() {
                enum_error = Some(format!("EnumAdapters1({idx}) failed (0x{:08x})", hr as u32));
                break;
            }
            // SAFETY: `adapter` is a non-null IDXGIAdapter1 COM pointer whose first word is its vtable.
            let adapter_vtbl = unsafe { *(adapter as *const *const *const c_void) };
            // SAFETY: Slot 10 of IDXGIAdapter1 vtable is `GetDesc1`; slot 2 is `IUnknown::Release`.
            let get_desc1: GetDesc1Fn = unsafe { std::mem::transmute(*adapter_vtbl.add(10)) };
            // SAFETY: Slot 2 of any COM interface vtable is `IUnknown::Release`.
            let adapter_release: ReleaseFn = unsafe { std::mem::transmute(*adapter_vtbl.add(2)) };

            // SAFETY: `DXGI_ADAPTER_DESC1` is a plain C struct where all-zero bits are valid.
            let mut desc: DXGI_ADAPTER_DESC1 = unsafe { std::mem::zeroed() };
            // SAFETY: `adapter` is valid and `desc` is properly aligned and writable.
            let dhr = unsafe { get_desc1(adapter, &mut desc) };
            // SAFETY: Release our COM reference to `adapter`.
            unsafe { adapter_release(adapter) };

            if dhr != S_OK {
                enum_error = Some(format!("GetDesc1({idx}) failed (0x{:08x})", dhr as u32));
                break;
            }

            let flags = desc.Flags;
            let skip = (flags & DXGI_ADAPTER_FLAG_SOFTWARE) != 0
                || (flags & DXGI_ADAPTER_FLAG_REMOTE) != 0;
            if !skip {
                let dedicated = (desc.DedicatedVideoMemory as u64).min(MAX_SAFE_INT);
                let (vendor, kind, mem) = classify_dxgi_adapter(desc.VendorId, dedicated);
                adapters.push(DxgiAdapter {
                    luid: (desc.AdapterLuid.HighPart as u32, desc.AdapterLuid.LowPart),
                    description: utf16_to_string(&desc.Description),
                    vendor_id: desc.VendorId,
                    device_id: desc.DeviceId,
                    subsys_id: desc.SubSysId,
                    revision: desc.Revision,
                    dedicated_video_memory: dedicated,
                    vendor,
                    kind,
                    mem,
                });
            }
            idx = idx.saturating_add(1);
        }

        // SAFETY: Release our COM reference to `factory`.
        unsafe { factory_release(factory) };
        if let Some(err) = enum_error {
            return Err(err);
        }
        Ok(adapters)
    }

    pub struct PdhSession {
        query: PDH_HQUERY,
        engine_counter: PDH_HCOUNTER,
        mem_counter: PDH_HCOUNTER,
        aggregator: PdhAggregator,
    }

    impl PdhSession {
        pub fn open() -> Option<Self> {
            let mut query: PDH_HQUERY = ptr::null_mut();
            // SAFETY: `PdhOpenQueryW` initializes `query` with a valid PDH handle on `ERROR_SUCCESS`.
            if unsafe { PdhOpenQueryW(ptr::null(), 0, &mut query) } != ERROR_SUCCESS
                || query.is_null()
            {
                return None;
            }
            let mut engine_counter: PDH_HCOUNTER = ptr::null_mut();
            let mut mem_counter: PDH_HCOUNTER = ptr::null_mut();
            let eng_path = wide_nul(r"\GPU Engine(*)\Utilization Percentage");
            let mem_path = wide_nul(r"\GPU Adapter Memory(*)\Dedicated Usage");
            // SAFETY: `query` is open and `eng_path` is a valid NUL-terminated UTF-16 string.
            let e_ok =
                unsafe { PdhAddEnglishCounterW(query, eng_path.as_ptr(), 0, &mut engine_counter) }
                    == ERROR_SUCCESS;
            // SAFETY: `query` is open and `mem_path` is a valid NUL-terminated UTF-16 string.
            let m_ok =
                unsafe { PdhAddEnglishCounterW(query, mem_path.as_ptr(), 0, &mut mem_counter) }
                    == ERROR_SUCCESS;
            if !e_ok && !m_ok {
                // SAFETY: `query` is a valid open handle owned exclusively by this function.
                unsafe { PdhCloseQuery(query) };
                return None;
            }
            Some(Self {
                query,
                engine_counter: if e_ok {
                    engine_counter
                } else {
                    ptr::null_mut()
                },
                mem_counter: if m_ok { mem_counter } else { ptr::null_mut() },
                aggregator: PdhAggregator::new(),
            })
        }

        pub fn collect(&mut self) -> Result<(HashMap<Luid, f64>, HashMap<Luid, u64>), String> {
            // SAFETY: `self.query` is an open PDH query handle owned by `self`.
            let status = unsafe { PdhCollectQueryData(self.query) };
            if status != ERROR_SUCCESS {
                return Err(format!("PdhCollectQueryData failed (0x{status:08x})"));
            }
            let engine_items = if !self.engine_counter.is_null() {
                read_counter_array(self.engine_counter)
            } else {
                Vec::new()
            };
            let refs: Vec<(&str, f64)> = engine_items
                .iter()
                .map(|(name, val)| (name.as_str(), *val))
                .collect();
            let util = self.aggregator.collect_engine(&refs);

            let mut mem_by_luid = HashMap::new();
            if !self.mem_counter.is_null() {
                for (name, val) in read_counter_array(self.mem_counter) {
                    if let Some(luid) = parse_memory_instance(&name)
                        && val.is_finite()
                        && val >= 0.0
                    {
                        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                        let bytes = (val.round() as u64).min(MAX_SAFE_INT);
                        *mem_by_luid.entry(luid).or_insert(0u64) = mem_by_luid
                            .get(&luid)
                            .copied()
                            .unwrap_or(0)
                            .saturating_add(bytes);
                    }
                }
            }
            Ok((util, mem_by_luid))
        }
    }

    impl Drop for PdhSession {
        fn drop(&mut self) {
            if !self.query.is_null() {
                // SAFETY: Closing a valid PDH query handle once on drop.
                unsafe { PdhCloseQuery(self.query) };
                self.query = ptr::null_mut();
            }
        }
    }

    fn read_counter_array(counter: PDH_HCOUNTER) -> Vec<(String, f64)> {
        let mut buf_size: u32 = 0;
        let mut item_count: u32 = 0;
        // SAFETY: Sizing call with null buffer writes the required byte size into `buf_size`.
        let status = unsafe {
            PdhGetFormattedCounterArrayW(
                counter,
                PDH_FMT_DOUBLE,
                &mut buf_size,
                &mut item_count,
                ptr::null_mut(),
            )
        };
        if status != PDH_MORE_DATA || buf_size == 0 {
            return Vec::new();
        }
        let item_size = size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>();
        let slots = (buf_size as usize).div_ceil(item_size).max(1);
        let alloc_bytes = slots.saturating_mul(item_size);
        let Ok(alloc_u32) = u32::try_from(alloc_bytes) else {
            return Vec::new();
        };
        // SAFETY: `PDH_FMT_COUNTERVALUE_ITEM_W` is a C POD struct valid when zero-initialized.
        let mut aligned: Vec<PDH_FMT_COUNTERVALUE_ITEM_W> =
            vec![unsafe { std::mem::zeroed() }; slots];
        buf_size = alloc_u32;

        // SAFETY: `aligned` is properly aligned for `PDH_FMT_COUNTERVALUE_ITEM_W` and has
        // `buf_size` writable bytes for the array and trailing UTF-16 instance names.
        let status = unsafe {
            PdhGetFormattedCounterArrayW(
                counter,
                PDH_FMT_DOUBLE,
                &mut buf_size,
                &mut item_count,
                aligned.as_mut_ptr(),
            )
        };
        if status != ERROR_SUCCESS {
            return Vec::new();
        }

        let count = (item_count as usize).min(slots);
        let buf_start = aligned.as_ptr() as usize;
        let buf_end = buf_start.saturating_add(alloc_bytes);
        let mut out = Vec::with_capacity(count);

        for item in &aligned[..count] {
            if item.szName.is_null() || !is_pdh_sample_ok(item.FmtValue.CStatus) {
                continue;
            }
            let name_addr = item.szName as usize;
            if name_addr < buf_start || name_addr >= buf_end || name_addr % align_of::<u16>() != 0 {
                continue;
            }
            let max_u16 = ((buf_end - name_addr) / size_of::<u16>()).min(512);
            // SAFETY: `item.szName` is 2-byte aligned and `[name_addr, name_addr + max_u16*2)`
            // lies completely inside `aligned`.
            let slice = unsafe { std::slice::from_raw_parts(item.szName, max_u16) };
            let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            let name = String::from_utf16_lossy(&slice[..len]);
            // SAFETY: `PDH_FMT_DOUBLE` was requested and `CStatus` is valid/new data, so
            // the `doubleValue` union field is initialized.
            let val = unsafe { item.FmtValue.Anonymous.doubleValue };
            out.push((name, val));
        }
        out
    }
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
    fn engine_instances_group_by_luid_and_type() {
        let raw = fixture("pdh-dual.txt");
        let samples = parse_fixture_lines(&raw);
        let mut agg = PdhAggregator::new();
        assert!(agg.collect_engine(&samples).is_empty());
        let res = agg.collect_engine(&samples);
        assert_eq!(res.get(&(0, 0x0001_0001)), Some(&12.0));
        assert_eq!(res.get(&(0, 0x0001_0002)), Some(&76.5));
    }

    #[test]
    fn busiest_engine_type_wins() {
        let raw = fixture("pdh-single.txt");
        let samples = parse_fixture_lines(&raw);
        let mut agg = PdhAggregator::new();
        let _ = agg.collect_engine(&samples);
        let res = agg.collect_engine(&samples);
        // 3D sums to 42.5, VideoDecode is 60.2, Copy is 5.1 -> 60.2 wins.
        assert_eq!(res.get(&(0, 0x0001_2345)), Some(&60.2));
    }

    #[test]
    fn first_collection_reports_no_rate() {
        let raw = fixture("pdh-single.txt");
        let samples = parse_fixture_lines(&raw);
        let mut agg = PdhAggregator::new();
        assert!(agg.collect_engine(&samples).is_empty());
    }

    #[test]
    fn over_range_values_are_rejected() {
        let mut agg = PdhAggregator::new();
        let samples = [
            ("pid_1_luid_0x0_0x1_phys_0_eng_0_engtype_3D", 100.4),
            ("pid_2_luid_0x0_0x2_phys_0_eng_0_engtype_3D", 100.6),
            ("pid_3_luid_0x0_0x3_phys_0_eng_0_engtype_3D", -1.0),
            ("pid_4_luid_0x0_0x4_phys_0_eng_0_engtype_3D", f64::NAN),
        ];
        let _ = agg.collect_engine(&samples);
        let res = agg.collect_engine(&samples);
        assert_eq!(res.get(&(0, 1)), Some(&100.0), "100.4 clamped to 100.0");
        assert!(!res.contains_key(&(0, 2)), "100.6 rejected");
        assert!(!res.contains_key(&(0, 3)), "negative rejected");
        assert!(!res.contains_key(&(0, 4)), "NaN rejected");
    }

    #[test]
    fn pdh_accepts_valid_and_new_data_status() {
        assert!(is_pdh_sample_ok(0)); // PDH_CSTATUS_VALID_DATA
        assert!(is_pdh_sample_ok(1)); // PDH_CSTATUS_NEW_DATA
        assert!(!is_pdh_sample_ok(0x8000_07D5)); // PDH_CSTATUS_NO_DATA
    }

    #[test]
    fn windows_reordered_adapters_keep_stable_ids() {
        let a1 = DxgiAdapter {
            luid: (0, 0x1001),
            description: "NVIDIA GeForce RTX 4090".into(),
            vendor_id: 0x10de,
            device_id: 0x2684,
            subsys_id: 0x1111,
            revision: 0xa1,
            dedicated_video_memory: 24 * 1024 * 1024 * 1024,
            vendor: Vendor::Nvidia,
            kind: GpuKind::Discrete,
            mem: MemKind::Dedicated,
        };
        let a2 = DxgiAdapter {
            luid: (0, 0x2002),
            ..a1.clone()
        };
        let pdh_u = HashMap::from([((0, 0x1001), 15.0), ((0, 0x2002), 80.0)]);
        let pdh_m = HashMap::new();
        let nv = HashMap::new();

        let order1 = merge_windows_adapters(&[a1.clone(), a2.clone()], &nv, &pdh_u, &pdh_m);
        let order2 = merge_windows_adapters(&[a2, a1], &nv, &pdh_u, &pdh_m);
        assert_eq!(order1, order2);
        assert_ne!(order1[0].id, order1[1].id);
        assert_eq!(order1[0].util, Some(15.0));
        assert_eq!(order1[1].util, Some(80.0));
    }

    #[test]
    fn windows_nvidia_identity_survives_cli_outage_and_partial_results() {
        let card1 = DxgiAdapter {
            luid: (0, 0x1001),
            description: "NVIDIA GeForce RTX 4090".into(),
            vendor_id: 0x10de,
            device_id: 0x2684,
            subsys_id: 0x1111,
            revision: 0xa1,
            dedicated_video_memory: 24 * 1024 * 1024 * 1024,
            vendor: Vendor::Nvidia,
            kind: GpuKind::Discrete,
            mem: MemKind::Dedicated,
        };
        let card2 = DxgiAdapter {
            luid: (0, 0x1002),
            description: "NVIDIA GeForce RTX 3090".into(),
            vendor_id: 0x10de,
            device_id: 0x2204,
            subsys_id: 0x2222,
            revision: 0xa1,
            dedicated_video_memory: 24 * 1024 * 1024 * 1024,
            vendor: Vendor::Nvidia,
            kind: GpuKind::Discrete,
            mem: MemKind::Dedicated,
        };
        let adapters = [card1, card2];
        let pdh_u = HashMap::from([((0, 0x1001), 10.0), ((0, 0x1002), 20.0)]);
        let pdh_m = HashMap::new();
        let mut cache = HashMap::new();

        // Tick 0 / outage: empty nvidia-smi map -> both cards get stable DXGI IDs.
        let outage = merge_windows_adapters_with_cache(
            &adapters,
            &HashMap::new(),
            &pdh_u,
            &pdh_m,
            &mut cache,
        );
        assert_eq!(outage.len(), 2);
        // 0x2204 (RTX 3090) sorts before 0x2684 (RTX 4090).
        assert_eq!(outage[0].model, "NVIDIA GeForce RTX 3090");
        assert_eq!(outage[1].model, "NVIDIA GeForce RTX 4090");

        // Partial nvidia-smi (only RTX 4090 returned): RTX 4090 gets CLI metrics with SAME ID;
        // RTX 3090 is NOT suppressed and keeps its DXGI/PDH view and SAME ID!
        let nv_rows = nvidia::parse(&fixture("nvidia-smi-single.csv"));
        let nv_map: HashMap<_, _> = nv_rows
            .into_iter()
            .map(|r| (r.pci_addr.clone(), r))
            .collect();
        let partial =
            merge_windows_adapters_with_cache(&adapters, &nv_map, &pdh_u, &pdh_m, &mut cache);
        assert_eq!(partial.len(), 2);
        assert_eq!(partial[0].id, outage[0].id);
        assert_eq!(partial[1].id, outage[1].id);
        assert_eq!(partial[0].model, "NVIDIA GeForce RTX 3090");
        assert_eq!(partial[0].src, UtilSource::PdhEngine);
        assert_eq!(partial[0].util, Some(20.0));
        assert_eq!(partial[1].model, "NVIDIA GeForce RTX 4090");
        assert_eq!(partial[1].src, UtilSource::NvidiaSmi);
        assert_eq!(partial[1].util, Some(62.0));

        // Reduced query (pci_vendor_device = None) WITH verified cache from the prior full query
        // assigns RTX 4090 to RTX 4090 and leaves RTX 3090 on PDH.
        let reduced_rows = nvidia::parse_reduced(
            "00000000:01:00.0, 560.35.03, 55, 4096, 24564, 61, 200.0, 450.0, NVIDIA GeForce RTX 4090\n",
        );
        let reduced_map: HashMap<_, _> = reduced_rows
            .into_iter()
            .map(|r| (r.pci_addr.clone(), r))
            .collect();
        let reduced_cached =
            merge_windows_adapters_with_cache(&adapters, &reduced_map, &pdh_u, &pdh_m, &mut cache);
        assert_eq!(reduced_cached[0].id, outage[0].id);
        assert_eq!(reduced_cached[1].id, outage[1].id);
        assert_eq!(reduced_cached[0].model, "NVIDIA GeForce RTX 3090");
        assert_eq!(reduced_cached[0].src, UtilSource::PdhEngine);
        assert_eq!(reduced_cached[0].util, Some(20.0));
        assert_eq!(reduced_cached[1].model, "NVIDIA GeForce RTX 4090");
        assert_eq!(reduced_cached[1].src, UtilSource::NvidiaSmi);
        assert_eq!(reduced_cached[1].util, Some(55.0));

        // Uncached reduced query NEVER guesses by cardinality or model name — even when DXGI
        // temporarily reports only the 3090 while reduced CLI reports the 4090, then restores both!
        let mut fresh_cache = HashMap::new();
        let step1 = merge_windows_adapters_with_cache(
            &adapters,
            &reduced_map,
            &pdh_u,
            &pdh_m,
            &mut fresh_cache,
        );
        assert_eq!(step1[0].model, "NVIDIA GeForce RTX 3090");
        assert_eq!(step1[0].src, UtilSource::PdhEngine);
        assert_eq!(step1[0].util, Some(20.0));
        assert_eq!(step1[1].model, "NVIDIA GeForce RTX 4090");
        assert_eq!(step1[1].src, UtilSource::PdhEngine);
        assert_eq!(step1[1].util, Some(10.0));
        assert!(
            fresh_cache.is_empty(),
            "reduced row must never populate cache"
        );

        let step2 = merge_windows_adapters_with_cache(
            std::slice::from_ref(&adapters[1]),
            &reduced_map,
            &pdh_u,
            &pdh_m,
            &mut fresh_cache,
        );
        assert_eq!(step2.len(), 1);
        assert_eq!(step2[0].id, outage[0].id);
        assert_eq!(step2[0].model, "NVIDIA GeForce RTX 3090");
        assert_eq!(step2[0].src, UtilSource::PdhEngine);
        assert_eq!(step2[0].util, Some(20.0));
        assert!(
            fresh_cache.is_empty(),
            "single-adapter shortcut must never learn from reduced row"
        );

        let step3 = merge_windows_adapters_with_cache(
            &adapters,
            &reduced_map,
            &pdh_u,
            &pdh_m,
            &mut fresh_cache,
        );
        assert_eq!(step3[0].id, outage[0].id);
        assert_eq!(step3[0].model, "NVIDIA GeForce RTX 3090");
        assert_eq!(step3[0].src, UtilSource::PdhEngine);
        assert_eq!(step3[0].util, Some(20.0));
        assert_eq!(step3[1].id, outage[1].id);
        assert_eq!(step3[1].model, "NVIDIA GeForce RTX 4090");
        assert_eq!(step3[1].src, UtilSource::PdhEngine);
        assert_eq!(step3[1].util, Some(10.0));

        // Dropping the 4090 from DXGI prunes its verified cache entry instead of reassigning to 3090.
        let after_drop = merge_windows_adapters_with_cache(
            std::slice::from_ref(&adapters[1]),
            &reduced_map,
            &pdh_u,
            &pdh_m,
            &mut cache,
        );
        assert_eq!(after_drop[0].id, outage[0].id);
        assert_eq!(after_drop[0].model, "NVIDIA GeForce RTX 3090");
        assert_eq!(after_drop[0].src, UtilSource::PdhEngine);
        assert!(cache.is_empty());

        // Two identical NVIDIA cards have ambiguous PCI-to-LUID order -> keep per-LUID PDH readings.
        let twin1 = adapters[0].clone();
        let twin2 = DxgiAdapter {
            luid: (0, 0x2002),
            ..twin1.clone()
        };
        let twin_pdh = HashMap::from([((0, 0x1001), 11.0), ((0, 0x2002), 88.0)]);
        let twin_res = merge_windows_adapters(&[twin1, twin2], &nv_map, &twin_pdh, &pdh_m);
        assert_eq!(twin_res.len(), 2);
        assert_ne!(twin_res[0].id, twin_res[1].id);
        assert_eq!(twin_res[0].src, UtilSource::PdhEngine);
        assert_eq!(twin_res[0].util, Some(11.0));
        assert_eq!(twin_res[1].src, UtilSource::PdhEngine);
        assert_eq!(twin_res[1].util, Some(88.0));
    }

    #[test]
    fn verified_current_row_beats_stale_cached_lower_pci_address() {
        let card4090 = DxgiAdapter {
            luid: (0, 0x1001),
            description: "NVIDIA GeForce RTX 4090".into(),
            vendor_id: 0x10de,
            device_id: 0x2684,
            subsys_id: 0x1111,
            revision: 0xa1,
            dedicated_video_memory: 24 * 1024 * 1024 * 1024,
            vendor: Vendor::Nvidia,
            kind: GpuKind::Discrete,
            mem: MemKind::Dedicated,
        };
        let card3090 = DxgiAdapter {
            luid: (0, 0x1002),
            description: "NVIDIA GeForce RTX 3090".into(),
            vendor_id: 0x10de,
            device_id: 0x2204,
            subsys_id: 0x2222,
            revision: 0xa1,
            dedicated_video_memory: 24 * 1024 * 1024 * 1024,
            vendor: Vendor::Nvidia,
            kind: GpuKind::Discrete,
            mem: MemKind::Dedicated,
        };
        let adapters = [card4090, card3090];
        let pdh_u = HashMap::from([((0, 0x1001), 10.0), ((0, 0x1002), 20.0)]);
        let pdh_m = HashMap::new();

        // Seed cache from dual full CSV: 01:00.0 = 4090 (62%), 02:00.0 = 3090 (18%).
        let dual_csv = fixture("nvidia-smi-dual.csv");
        let seed_map: HashMap<_, _> = nvidia::parse(&dual_csv)
            .into_iter()
            .map(|r| (r.pci_addr.clone(), r))
            .collect();
        let mut cache = HashMap::new();
        let seeded =
            merge_windows_adapters_with_cache(&adapters, &seed_map, &pdh_u, &pdh_m, &mut cache);
        assert_eq!(seeded[0].model, "NVIDIA GeForce RTX 3090, Founders");
        assert_eq!(seeded[0].util, Some(18.0));
        assert_eq!(seeded[1].model, "NVIDIA GeForce RTX 4090");
        assert_eq!(seeded[1].util, Some(62.0));

        // Case A: bus addresses swap AND lower address (01:00.0) has [N/A] device ID while
        // higher address (02:00.0) carries verified 4090 (0x268410DE).
        // Pass 1 must match verified 02:00.0 -> 4090 and invalidate stale 01:00.0 -> 4090!
        let swapped_a = dual_csv
            .replace(
                "00000000:01:00.0, 0x268410DE",
                "00000000:02:00.0, 0x268410DE",
            )
            .replace("00000000:02:00.0, 0x220410DE", "00000000:01:00.0, [N/A]");
        let map_a: HashMap<_, _> = nvidia::parse(&swapped_a)
            .into_iter()
            .map(|r| (r.pci_addr.clone(), r))
            .collect();
        for _ in 0..2 {
            let res =
                merge_windows_adapters_with_cache(&adapters, &map_a, &pdh_u, &pdh_m, &mut cache);
            assert_eq!(res[0].id, seeded[0].id);
            assert_eq!(res[1].id, seeded[1].id);
            // 3090 keeps per-LUID PDH (20%) instead of stealing 4090's identity.
            assert_eq!(res[0].model, "NVIDIA GeForce RTX 3090");
            assert_eq!(res[0].src, UtilSource::PdhEngine);
            assert_eq!(res[0].util, Some(20.0));
            // 4090 gets its verified 62% CLI row at 02:00.0.
            assert_eq!(res[1].model, "NVIDIA GeForce RTX 4090");
            assert_eq!(res[1].src, UtilSource::NvidiaSmi);
            assert_eq!(res[1].util, Some(62.0));
            // Stale 01:00.0 entry was invalidated; only verified 02:00.0 -> 4090 remains.
            assert!(!cache.contains_key("0000:01:00.0"));
            assert_eq!(cache.get("0000:02:00.0").map(|l| l.luid), Some((0, 0x1001)));
        }

        // Case B (reverse address order): re-seed, then swap so lower address (01:00.0) has
        // verified 3090 (0x220410DE) and higher address (02:00.0) has [N/A].
        let mut cache_b = HashMap::new();
        let _ =
            merge_windows_adapters_with_cache(&adapters, &seed_map, &pdh_u, &pdh_m, &mut cache_b);
        let swapped_b = dual_csv
            .replace("00000000:01:00.0, 0x268410DE", "00000000:02:00.0, [N/A]")
            .replace(
                "00000000:02:00.0, 0x220410DE",
                "00000000:01:00.0, 0x220410DE",
            );
        let map_b: HashMap<_, _> = nvidia::parse(&swapped_b)
            .into_iter()
            .map(|r| (r.pci_addr.clone(), r))
            .collect();
        for _ in 0..2 {
            let res =
                merge_windows_adapters_with_cache(&adapters, &map_b, &pdh_u, &pdh_m, &mut cache_b);
            assert_eq!(res[0].id, seeded[0].id);
            assert_eq!(res[1].id, seeded[1].id);
            // 3090 gets its verified 18% CLI row at 01:00.0.
            assert_eq!(res[0].model, "NVIDIA GeForce RTX 3090, Founders");
            assert_eq!(res[0].src, UtilSource::NvidiaSmi);
            assert_eq!(res[0].util, Some(18.0));
            // 4090 falls back cleanly to per-LUID PDH (10%), never taking 02:00.0's stale 3090 link.
            assert_eq!(res[1].model, "NVIDIA GeForce RTX 4090");
            assert_eq!(res[1].src, UtilSource::PdhEngine);
            assert_eq!(res[1].util, Some(10.0));
            assert!(!cache_b.contains_key("0000:02:00.0"));
            assert_eq!(
                cache_b.get("0000:01:00.0").map(|l| l.luid),
                Some((0, 0x1002))
            );
        }
    }

    #[test]
    fn windows_amd_apu_reserved_memory_is_not_dedicated_vram() {
        let (vendor, kind, mem) = classify_dxgi_adapter(0x1002, 2 * 1024 * 1024 * 1024);
        assert_eq!(vendor, Vendor::Amd);
        assert_eq!(kind, GpuKind::Unknown);
        assert_eq!(mem, MemKind::Unknown);

        let apu = DxgiAdapter {
            luid: (0, 0x3001),
            description: "AMD Radeon 780M Graphics".into(),
            vendor_id: 0x1002,
            device_id: 0x15bf,
            subsys_id: 0,
            revision: 0,
            dedicated_video_memory: 2 * 1024 * 1024 * 1024,
            vendor,
            kind,
            mem,
        };
        let pdh_u = HashMap::from([((0, 0x3001), 25.0)]);
        let pdh_m = HashMap::from([((0, 0x3001), 512 * 1024 * 1024)]);
        let gpus = merge_windows_adapters(&[apu], &HashMap::new(), &pdh_u, &pdh_m);
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0].vram, None);
    }
}
