# GPU Collector Test Fixtures

Each fixture records its provenance: platform, kernel/tool version, access level, and **real** or **synthetic**. No UUIDs, serials, or hostnames are included.

- `mali-rk3568/` — **real**, captured read-only as ordinary user from RK3568 (Debian aarch64, Linux 5.10.110). Includes `fde60000.gpu` devfreq node, `gpuinfo`, `of_node/compatible`, `thermal_zone0` (`soc-thermal`), `thermal_zone1` (`gpu-thermal`), plus non-GPU nodes (`fde40000.npu`, `dmc`, `fdf40000.rkvenc`, `fdf80200.rkvdec`, DRM `card0` display-subsystem, DRM `card1` RKNPU) that must be ignored.
- `i915-raptorlake/` — **real**, captured read-only as ordinary user from Intel Raptor Lake-P UHD `8086:a7a8` (Arch Linux x86_64, Linux 7.3.11-arch1-2), with two `rc6_residency_ms` snapshots 2 s apart (`1263681` and `1265704`) and relevant `pci.ids` lines.
- `i915-jasperlake/` — **real** (values from read-only ordinary-user probe on Arch Linux x86_64, Linux 7.2.11), Intel Jasper Lake UHD `8086:4e71` on `card0`, PCI `0000:00:02.0`.
- `ioreg-agx-m5.txt` — **real** (reduced to `IOAccelerator` / `AGXAcceleratorG17G` properties from read-only ordinary-user probe on macOS Apple M5 via `/usr/sbin/ioreg -r -c IOAccelerator -d 1 -l -w0`).
- `nvidia-smi-single.csv`, `nvidia-smi-dual.csv`, `nvidia-smi-mig.csv`, `nvidia-smi-na.csv` — **synthetic**, based on NVIDIA `nvidia-smi --query-gpu` CSV documentation.
- `amdgpu-discrete/`, `amdgpu-apu/` — **synthetic**, based on Linux kernel `amdgpu` sysfs/hwmon documentation.
- `xe/` — **synthetic**, based on Linux kernel `xe` DRM driver sysfs documentation.
- `jetson/` — **synthetic**, based on NVIDIA Jetson Tegra sysfs documentation.
- `pdh-single.txt`, `pdh-dual.txt` — **synthetic**, based on Windows PDH `\GPU Engine(*)\Utilization Percentage` and `\GPU Adapter Memory(*)\Dedicated Usage` counter instance name syntax.
