# GPU Collector Test Fixtures

Each fixture records its provenance: platform, kernel/tool version, access level, and **real** or **synthetic**. No UUIDs, serials, or hostnames are included.

- `capability-cases.json` — **synthetic** shared capability-name grammar test vectors asserted by both Rust (`plugins/host/src/gpu.rs`) and JS (`web/test/gpu.test.mjs`).
- `mali-rk3568/` — **real** (idle probe), captured read-only as ordinary user from RK3568 (Debian aarch64, Linux 5.10.110). Contains `sys/class/devfreq/fde60000.gpu` (`load`, `cur_freq`, `max_freq`, `device/gpuinfo`, `device/of_node/compatible`, `device/uevent`), non-GPU `sys/class/devfreq/fde40000.npu` (`RKNPU`), `sys/class/drm/card0` (`rockchip-drm`), `sys/class/drm/card1` (`RKNPU`), `thermal_zone0` (`soc-thermal`), and `thermal_zone1` (`gpu-thermal`).
- `i915-raptorlake/` — **real**, captured read-only as ordinary user from Intel Raptor Lake-P UHD `8086:a7a8` (Arch Linux x86_64, Linux 7.3.11-arch1-2), with two `rc6_residency_ms` snapshots 2 s apart (`1263681` and `1265704`) and matching `/usr/share/hwdata/pci.ids` entries.
- `i915-jasperlake/` — **synthetic from probe values** (ordinary-user probe on Arch Linux x86_64, Linux 7.2.11 reported Intel Jasper Lake UHD `8086:4e71` on `card0`, PCI `0000:00:02.0`, clocks `0`/`900` MHz, RC6 readable; `rc6_residency_ms` `500000` is a synthetic placeholder counter).
- `ioreg-agx-m5.txt` — **synthetic reduction from real probe** (reduced to `IOAccelerator` / `AGXAcceleratorG17G` properties from ordinary-user probe on macOS Apple M5 via `/usr/sbin/ioreg -r -c IOAccelerator -d 1 -l -w0`: `model = "Apple M5"`, `Device Utilization % = 47`, `In use system memory = 2021539840`; `Alloc system memory`, `Renderer Utilization %`, `Tiler Utilization %` are synthetic values to verify they are ignored).
- `nvidia-smi-single.csv`, `nvidia-smi-dual.csv`, `nvidia-smi-mig.csv`, `nvidia-smi-na.csv` — **synthetic**, based on NVIDIA `nvidia-smi --query-gpu` CSV documentation (driver 550/560 format, unverified on hardware).
- `amdgpu-discrete/`, `amdgpu-apu/` — **synthetic**, based on Linux kernel `amdgpu` sysfs/hwmon documentation (including `mem_info_vram_vendor = unknown` on `amdgpu-apu` to model Linux kernels <= 6.7).
- `xe/` — **synthetic**, based on Linux kernel `xe` DRM driver sysfs documentation.
- `jetson/` — **synthetic**, based on NVIDIA Jetson L4T Tegra sysfs documentation.
- `pdh-single.txt`, `pdh-dual.txt` — **synthetic**, based on Windows PDH `\GPU Engine(*)\Utilization Percentage` and `\GPU Adapter Memory(*)\Dedicated Usage` counter instance name syntax.
