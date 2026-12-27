//! Windows DXGI + PDH GPU collector.
//!
//! **Status: unverified / fixture-only** — TONY-WIN-MINIPC was unreachable during
//! planning and implementation. Pure PDH instance-name parsing and aggregation
//! compile and are tested on every platform; DXGI/PDH FFI lives under `#[cfg(windows)]`.

use std::collections::HashMap;

/// 64-bit Windows LUID (`high`, `low`) formatted as `(u32, u32)`.
pub type Luid = (u32, u32);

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
    use std::ptr;

    use penatia_plugin_host_monitor::gpu::{GpuKind, MAX_SAFE_INT, MemKind, Vendor};
    use windows_sys::Win32::Foundation::{ERROR_SUCCESS, LUID, S_OK};
    use windows_sys::Win32::System::Performance::{
        PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_MORE_DATA, PdhAddEnglishCounterW,
        PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW,
    };

    use super::{Luid, PdhAggregator, parse_memory_instance};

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

    #[derive(Clone, Debug)]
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

    pub fn enumerate_dxgi() -> Vec<DxgiAdapter> {
        let mut factory: *mut c_void = ptr::null_mut();
        // SAFETY: `CreateDXGIFactory1` initializes `factory` with an AddRef'd
        // `IDXGIFactory1` COM interface pointer on `S_OK`.
        let hr = unsafe { CreateDXGIFactory1(&IID_IDXGIFACTORY1, &mut factory) };
        if hr != S_OK || factory.is_null() {
            return Vec::new();
        }
        let mut adapters = Vec::new();
        let factory_vtbl = unsafe { *(factory as *const *const *const c_void) };
        // IDXGIFactory1::EnumAdapters1 is vtable slot 12; IUnknown::Release is slot 2.
        type EnumAdapters1Fn = unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32;
        type ReleaseFn = unsafe extern "system" fn(*mut c_void) -> u32;
        type GetDesc1Fn = unsafe extern "system" fn(*mut c_void, *mut DXGI_ADAPTER_DESC1) -> i32;

        // SAFETY: Standard Windows COM vtable layout for IDXGIFactory1.
        let enum_adapters1: EnumAdapters1Fn = unsafe { std::mem::transmute(*factory_vtbl.add(12)) };
        let factory_release: ReleaseFn = unsafe { std::mem::transmute(*factory_vtbl.add(2)) };

        let mut idx = 0u32;
        loop {
            let mut adapter: *mut c_void = ptr::null_mut();
            // SAFETY: `factory` is a valid IDXGIFactory1 pointer; `adapter` receives an AddRef'd IDXGIAdapter1.
            let hr = unsafe { enum_adapters1(factory, idx, &mut adapter) };
            if hr == DXGI_ERROR_NOT_FOUND || hr != S_OK || adapter.is_null() {
                break;
            }
            let adapter_vtbl = unsafe { *(adapter as *const *const *const c_void) };
            // IDXGIAdapter1::GetDesc1 is vtable slot 10; IUnknown::Release is slot 2.
            let get_desc1: GetDesc1Fn = unsafe { std::mem::transmute(*adapter_vtbl.add(10)) };
            let adapter_release: ReleaseFn = unsafe { std::mem::transmute(*adapter_vtbl.add(2)) };

            let mut desc: DXGI_ADAPTER_DESC1 = unsafe { std::mem::zeroed() };
            // SAFETY: `adapter` is valid and `desc` is properly aligned.
            let dhr = unsafe { get_desc1(adapter, &mut desc) };
            // SAFETY: Release our COM reference to `adapter`.
            unsafe { adapter_release(adapter) };

            if dhr == S_OK {
                let flags = desc.Flags;
                let skip = (flags & DXGI_ADAPTER_FLAG_SOFTWARE as u32) != 0
                    || (flags & DXGI_ADAPTER_FLAG_REMOTE as u32) != 0;
                if !skip {
                    let vendor = match desc.VendorId {
                        0x10de => Vendor::Nvidia,
                        0x1002 => Vendor::Amd,
                        0x8086 => Vendor::Intel,
                        _ => Vendor::Other,
                    };
                    let dedicated = desc.DedicatedVideoMemory as u64;
                    let is_discrete = vendor == Vendor::Nvidia
                        || (vendor == Vendor::Amd && dedicated >= 512 * 1024 * 1024);
                    let (kind, mem) = if is_discrete && dedicated > 0 {
                        (GpuKind::Discrete, MemKind::Dedicated)
                    } else if vendor == Vendor::Intel && dedicated == 0 {
                        (GpuKind::Integrated, MemKind::Shared)
                    } else {
                        (GpuKind::Unknown, MemKind::Unknown)
                    };
                    adapters.push(DxgiAdapter {
                        luid: (desc.AdapterLuid.HighPart as u32, desc.AdapterLuid.LowPart),
                        description: utf16_to_string(&desc.Description),
                        vendor_id: desc.VendorId,
                        device_id: desc.DeviceId,
                        subsys_id: desc.SubSysId,
                        revision: desc.Revision,
                        dedicated_video_memory: dedicated.min(MAX_SAFE_INT),
                        vendor,
                        kind,
                        mem,
                    });
                }
            }
            idx = idx.saturating_add(1);
        }

        // SAFETY: Release our COM reference to `factory`.
        unsafe { factory_release(factory) };
        adapters
    }

    pub struct PdhSession {
        query: isize,
        engine_counter: isize,
        mem_counter: isize,
        aggregator: PdhAggregator,
    }

    impl PdhSession {
        pub fn open() -> Option<Self> {
            let mut query: isize = 0;
            // SAFETY: `PdhOpenQueryW` initializes `query` on `ERROR_SUCCESS`.
            if unsafe { PdhOpenQueryW(ptr::null(), 0, &mut query) } != ERROR_SUCCESS {
                return None;
            }
            let mut engine_counter: isize = 0;
            let mut mem_counter: isize = 0;
            let eng_path = wide_nul(r"\GPU Engine(*)\Utilization Percentage");
            let mem_path = wide_nul(r"\GPU Adapter Memory(*)\Dedicated Usage");
            // SAFETY: `query` is open and paths are NUL-terminated UTF-16.
            let e_ok =
                unsafe { PdhAddEnglishCounterW(query, eng_path.as_ptr(), 0, &mut engine_counter) }
                    == ERROR_SUCCESS;
            let m_ok =
                unsafe { PdhAddEnglishCounterW(query, mem_path.as_ptr(), 0, &mut mem_counter) }
                    == ERROR_SUCCESS;
            if !e_ok && !m_ok {
                unsafe { PdhCloseQuery(query) };
                return None;
            }
            Some(Self {
                query,
                engine_counter: if e_ok { engine_counter } else { 0 },
                mem_counter: if m_ok { mem_counter } else { 0 },
                aggregator: PdhAggregator::new(),
            })
        }

        pub fn collect(&mut self) -> (HashMap<Luid, f64>, HashMap<Luid, u64>) {
            // SAFETY: `self.query` is an open PDH query handle.
            if unsafe { PdhCollectQueryData(self.query) } != ERROR_SUCCESS {
                return (HashMap::new(), HashMap::new());
            }
            let engine_items = if self.engine_counter != 0 {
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
            if self.mem_counter != 0 {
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
            (util, mem_by_luid)
        }
    }

    impl Drop for PdhSession {
        fn drop(&mut self) {
            if self.query != 0 {
                // SAFETY: Closing a valid PDH query handle once on drop.
                unsafe { PdhCloseQuery(self.query) };
            }
        }
    }

    fn read_counter_array(counter: isize) -> Vec<(String, f64)> {
        let mut buf_size: u32 = 0;
        let mut item_count: u32 = 0;
        // SAFETY: Sizing call with null buffer returns required byte size in `buf_size`.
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
        let mut raw = vec![0u8; buf_size as usize];
        // SAFETY: `raw` has `buf_size` bytes for PDH_FMT_COUNTERVALUE_ITEM_W array + string data.
        let status = unsafe {
            PdhGetFormattedCounterArrayW(
                counter,
                PDH_FMT_DOUBLE,
                &mut buf_size,
                &mut item_count,
                raw.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>(),
            )
        };
        if status != ERROR_SUCCESS {
            return Vec::new();
        }
        let items = unsafe {
            std::slice::from_raw_parts(
                raw.as_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>(),
                item_count as usize,
            )
        };
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            if item.szName.is_null() || item.FmtValue.CStatus != 0 {
                continue;
            }
            let mut len = 0usize;
            // SAFETY: `szName` is a NUL-terminated UTF-16 string inside `raw`.
            unsafe {
                while *item.szName.add(len) != 0 && len < 512 {
                    len += 1;
                }
                let slice = std::slice::from_raw_parts(item.szName, len);
                let name = String::from_utf16_lossy(slice);
                let val = item.FmtValue.Anonymous.doubleValue;
                out.push((name, val));
            }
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
}
