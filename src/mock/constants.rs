//! Constants used throughout the mock server

// Copyright 2025 Lablup Inc. and Jeongkyu Shin
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

// General configuration constants
pub const DEFAULT_NVIDIA_GPU_NAME: &str = "NVIDIA B200 192GB HBM3";
pub const DEFAULT_NVIDIA_DRIVER_VERSION: &str = "580.82.07";
pub const DEFAULT_CUDA_VERSION: &str = "13.0";
/// Default device name for the AMD GPU mock: the libdrm marketing name the
/// Linux AMD plugin reports (no memory suffix), for the MI300X, the one
/// Instinct board the repository has measured numbers for (#447, #469).
pub const DEFAULT_AMD_GPU_NAME: &str = "AMD Instinct MI300X";
#[allow(dead_code)] // Not used by the mock server; left for a mock-specific cleanup.
pub const DEFAULT_AMD_INSTINCT_NAME: &str = "AMD Instinct MI300X 192GB";
/// amdgpu DRM driver version, in the `major.minor.patch` form the Linux AMD
/// plugin writes as `Driver Version` (the amdgpu KMS major is 3).
pub const DEFAULT_AMD_DRIVER_VERSION: &str = "3.61.0";
pub const DEFAULT_AMD_ROCM_VERSION: &str = "7.0.2";
/// Usable VRAM an MI300X reports (191.69 GiB), as recorded in
/// `src/ui/local_details.rs`.
pub const AMD_MI300X_VRAM_BYTES: u64 = 205_822_885_888;
/// MI300X board power cap, the `Power Cap` the plugin reads from hwmon.
pub const AMD_MI300X_POWER_CAP_WATTS: u32 = 750;
/// Default device name for the Intel Gaudi mock: what the hl-smi reader's
/// `map_device_name` makes of `HL-325L`, the device in the repository's
/// hl-smi CSV samples.
pub const DEFAULT_GAUDI_NAME: &str = "Intel Gaudi 3 PCIe LP";
/// Habana driver version as the reader stores it (`1.22.1-97ec1a4` with the
/// revision stripped).
pub const DEFAULT_GAUDI_DRIVER_VERSION: &str = "1.22.1";
/// Gaudi 3 HBM as hl-smi reports it: 131072 MiB.
pub const GAUDI_MEMORY_MIB: u64 = 131_072;
/// Gaudi power limit hl-smi reports as `power.max` in the samples.
pub const GAUDI_POWER_MAX_WATTS: u32 = 850;
/// Default device name for the Tenstorrent mock: the luwen reader's
/// `"Tenstorrent {arch} {board_type}"` for a Wormhole n300. Grayskull is
/// skipped by the reader (luwen 0.8 sunset it), so no host serves one.
pub const DEFAULT_TENSTORRENT_NAME: &str = "Tenstorrent Wormhole n300";
/// Default device name for the Rebellions mock: `rbln-stat` reports the
/// SKU, here the ATOM Plus captured in `tests/fixtures/rbln-stat-loaded.json`.
pub const DEFAULT_REBELLIONS_NAME: &str = "RBLN-CA22";
pub const DEFAULT_FURIOSA_NAME: &str = "Furiosa RNGD";
/// Default device name for the Jetson mock. The reader takes the name from
/// `/proc/device-tree/model`; the mock keeps the module name it always used.
pub const DEFAULT_JETSON_NAME: &str = "NVIDIA Jetson AGX Orin";
/// CUDA version `nvidia-smi` prints on a JetPack 6 (L4T R36) Orin.
pub const DEFAULT_JETSON_CUDA_VERSION: &str = "12.6";
/// L4T release, the second field of `/etc/nv_tegra_release`
/// (`# R36 (release), REVISION: ...`), as the reader stores it.
pub const DEFAULT_JETSON_L4T_VERSION: &str = "R36";
/// Firmware version the Furiosa mock reports on `all_smi_gpu_info` and
/// `all_smi_furiosa_firmware_info`.
pub const DEFAULT_FURIOSA_FIRMWARE_VERSION: &str = "2025.3.0";
/// PEs per RNGD card; the reader reports the same count as `core_count`.
pub const FURIOSA_PES_PER_DEVICE: usize = 8;
/// Default device name for the AWS Neuron mock. Anchored on the
/// `trn1` generation, whose `neuron-ls` reports `device_name` as
/// `Trainium1`; the reader prefixes the vendor.
pub const DEFAULT_NEURON_NAME: &str = "AWS Trainium1";
/// Default device name for the Intel client GPU mock (issue #244): what the
/// Linux sysfs reader resolves PCI device `0x56A0` to, the Arc A770 (16 GB)
/// its own tests model. Override via `--gpu-name`.
pub const DEFAULT_INTEL_GPU_NAME: &str = "Intel Arc A770";
pub const NUM_GPUS: usize = 8;
pub const UPDATE_INTERVAL_SECS: u64 = 3;
pub const MAX_CONNECTIONS_PER_SERVER: usize = 10;
/// Seconds a connection may sit without a complete request header. The same as
/// the `Keep-Alive` timeout the responses advertise.
pub const CONNECTION_IDLE_TIMEOUT_SECS: u64 = 60;

// Disk size options in bytes
pub const DISK_SIZE_1TB: u64 = 1024 * 1024 * 1024 * 1024;
pub const DISK_SIZE_4TB: u64 = 4 * 1024 * 1024 * 1024 * 1024;
pub const DISK_SIZE_12TB: u64 = 12 * 1024 * 1024 * 1024 * 1024;

// CPU placeholders
#[allow(dead_code)] // Not used by the mock server; left for a mock-specific cleanup.
pub const PLACEHOLDER_CPU_UTIL: &str = "{{CPU_UTIL}}";
#[allow(dead_code)] // Not used by the mock server; left for a mock-specific cleanup.
pub const PLACEHOLDER_CPU_SOCKET0_UTIL: &str = "{{CPU_SOCKET0_UTIL}}";
#[allow(dead_code)] // Not used by the mock server; left for a mock-specific cleanup.
pub const PLACEHOLDER_CPU_SOCKET1_UTIL: &str = "{{CPU_SOCKET1_UTIL}}";
#[allow(dead_code)] // Not used by the mock server; left for a mock-specific cleanup.
pub const PLACEHOLDER_CPU_P_CORE_UTIL: &str = "{{CPU_P_CORE_UTIL}}";
#[allow(dead_code)] // Not used by the mock server; left for a mock-specific cleanup.
pub const PLACEHOLDER_CPU_E_CORE_UTIL: &str = "{{CPU_E_CORE_UTIL}}";
#[allow(dead_code)] // Not used by the mock server; left for a mock-specific cleanup.
pub const PLACEHOLDER_CPU_TEMP: &str = "{{CPU_TEMP}}";
#[allow(dead_code)] // Not used by the mock server; left for a mock-specific cleanup.
pub const PLACEHOLDER_CPU_POWER: &str = "{{CPU_POWER}}";

// System memory placeholders
#[allow(dead_code)] // Not used by the mock server; left for a mock-specific cleanup.
pub const PLACEHOLDER_SYS_MEMORY_USED: &str = "{{SYS_MEMORY_USED}}";
#[allow(dead_code)] // Not used by the mock server; left for a mock-specific cleanup.
pub const PLACEHOLDER_SYS_MEMORY_AVAILABLE: &str = "{{SYS_MEMORY_AVAILABLE}}";
#[allow(dead_code)] // Not used by the mock server; left for a mock-specific cleanup.
pub const PLACEHOLDER_SYS_MEMORY_FREE: &str = "{{SYS_MEMORY_FREE}}";
#[allow(dead_code)] // Not used by the mock server; left for a mock-specific cleanup.
pub const PLACEHOLDER_SYS_MEMORY_UTIL: &str = "{{SYS_MEMORY_UTIL}}";
#[allow(dead_code)] // Not used by the mock server; left for a mock-specific cleanup.
pub const PLACEHOLDER_SYS_SWAP_USED: &str = "{{SYS_SWAP_USED}}";
#[allow(dead_code)] // Not used by the mock server; left for a mock-specific cleanup.
pub const PLACEHOLDER_SYS_SWAP_FREE: &str = "{{SYS_SWAP_FREE}}";
#[allow(dead_code)] // Not used by the mock server; left for a mock-specific cleanup.
pub const PLACEHOLDER_SYS_MEMORY_BUFFERS: &str = "{{SYS_MEMORY_BUFFERS}}";
#[allow(dead_code)] // Not used by the mock server; left for a mock-specific cleanup.
pub const PLACEHOLDER_SYS_MEMORY_CACHED: &str = "{{SYS_MEMORY_CACHED}}";

// Disk placeholders
pub const PLACEHOLDER_DISK_AVAIL: &str = "{{DISK_AVAIL}}";
pub const PLACEHOLDER_DISK_TOTAL: &str = "{{DISK_TOTAL}}";
