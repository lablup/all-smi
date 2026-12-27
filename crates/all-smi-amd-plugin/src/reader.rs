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

use all_smi::device::GpuReader;
use all_smi::device::common::warn_throttled;
use all_smi::device::readers::common_cache::{DetailBuilder, DeviceStaticInfo};
use all_smi::device::types::{GpuInfo, MAX_GPU_FAN_RPM, ProcessInfo};
use all_smi::utils::get_hostname;
use libamdgpu_top::AMDGPU::{DeviceHandle, GPU_INFO, GpuMetrics, MetricsInfo};
use libamdgpu_top::stat::{self, FdInfoStat, ProcInfo};
use libamdgpu_top::{AppDeviceInfo, DevicePath, VramUsage};
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

// GPU metric validation constants
const MAX_GPU_UTILIZATION: f64 = 100.0; // Maximum utilization percentage
const MAX_GPU_POWER_WATTS: f64 = 1000.0; // Maximum power consumption in watts
const MAX_GPU_TEMP_CELSIUS: u32 = 125; // Maximum temperature in Celsius
const MAX_GPU_FREQ_MHZ: u32 = 5000; // Maximum frequency in MHz
const MAX_GPU_MEMORY_BYTES: u64 = 512 * 1024 * 1024 * 1024; // 512GB max memory

// Driver version validation constant
// Linux kernel versions typically don't exceed 999 for any component
const MAX_VERSION_COMPONENT: i32 = 999;

/// Cap a raw `sensors.fan_rpm` reading so a garbled `libamdgpu_top` sample
/// can never propagate `u32::MAX` into `GpuInfo::fan_speed_rpm` or the `Fan
/// Speed` detail string. Mirrors the same defence applied to temperature,
/// frequency, power, and memory a few lines below, and shares its bound
/// with the Windows ADL, Intel sysfs, and Intel Level Zero fan readings via
/// [`all_smi::device::types::MAX_GPU_FAN_RPM`].
fn clamp_fan_rpm(rpm: Option<u32>) -> Option<u32> {
    rpm.map(|value| value.min(MAX_GPU_FAN_RPM))
}

/// Convert a `gpu_metrics` socket power reading to watts.
///
/// The unit depends on the table's format revision, so one divisor cannot
/// serve every card. The amdgpu driver fills the dGPU tables (format 1:
/// `average_socket_power` up to v1.3, `curr_socket_power` on the v1.4 / v1.5
/// tables the Instinct MI300 series uses) in watts, and the APU tables
/// (formats 2 and 3) from SMU fields that are milliwatts on every SMU except
/// Renoir firmware new enough to report watts, which the table cannot tell
/// apart and which keeps its previous scaling here.
///
/// Returns `None` for the driver's unsupported sentinel and for a format
/// revision this reader does not know, so the caller falls back to hwmon
/// instead of publishing a guess.
fn metrics_socket_power_watts(format_revision: u8, raw: u32) -> Option<f64> {
    if raw == u32::from(u16::MAX) || raw == u32::MAX {
        return None;
    }
    let watts = match format_revision {
        1 => f64::from(raw),
        2 | 3 => f64::from(raw) / 1000.0,
        _ => return None,
    };
    Some(watts.clamp(0.0, MAX_GPU_POWER_WATTS))
}

/// Convert a `libamdgpu_top` hwmon power reading to watts.
///
/// `HwmonPower::value` is already whole watts: `libamdgpu_top` divides the
/// kernel's microwatt `power1_average` / `power1_input` by 1,000,000 before
/// handing it over. Dividing again reported an MI300X drawing 148 W as 0.148.
fn hwmon_power_watts(value: u32) -> f64 {
    f64::from(value).clamp(0.0, MAX_GPU_POWER_WATTS)
}

/// Pick the reported temperature from the edge sensor, falling back to the
/// junction (hotspot) sensor only when neither source exposes an edge sensor
/// at all.
///
/// The test is sensor presence, not a usable reading: a card that has an edge
/// sensor reporting 0 keeps that 0 rather than silently substituting the
/// junction value.
///
/// Instinct MI300-series boards expose no edge sensor, neither in
/// `gpu_metrics` nor in hwmon (only `temp2` junction and `temp3` mem), so
/// edge-only selection reported 0 °C for them. Cards that do report an edge
/// temperature keep using it unchanged.
fn select_temperature_celsius(
    metrics_edge: Option<u32>,
    hwmon_edge: Option<u32>,
    hwmon_junction: Option<u32>,
) -> u32 {
    metrics_edge
        .filter(|&t| t != 0)
        .or(hwmon_edge.filter(|&t| t != 0))
        .or_else(|| {
            if metrics_edge.is_none() && hwmon_edge.is_none() {
                hwmon_junction
            } else {
                None
            }
        })
        .unwrap_or(0)
        .min(MAX_GPU_TEMP_CELSIUS)
}

/// Read the kernel's `gpu_busy_percent` sysfs attribute.
///
/// Used only when `gpu_metrics` carries no GFX activity, e.g. a table revision
/// newer than `libamdgpu_top` can parse (MI300X on driver 6.19 emits v1.9).
fn read_gpu_busy_percent(sysfs_path: &std::path::Path) -> Option<f64> {
    std::fs::read_to_string(sysfs_path.join("gpu_busy_percent"))
        .ok()
        .and_then(|raw| parse_gpu_busy_percent(&raw))
}

fn parse_gpu_busy_percent(raw: &str) -> Option<f64> {
    raw.trim()
        .parse::<u32>()
        .ok()
        .map(|value| f64::from(value).clamp(0.0, MAX_GPU_UTILIZATION))
}

/// Write the plugin's three per-poll sensor readings into `detail` in the
/// shared reader conventions, returning the clamped tachometer value for
/// `GpuInfo::fan_speed_rpm`.
///
/// The link goes through [`all_smi::device::readers::detail_keys::insert_pcie_details`]
/// as bare `pcie_gen_current` / `pcie_width_current` numbers (the two
/// maxima are passed `None`, so AMD writes no `pcie_gen_max` or
/// `pcie_width_max`); the tachometer is written as [`FAN_SPEED_DETAIL_KEY`]
/// (which stays in `detail` for snapshots and the cross-reader overwrite
/// guard in `intel_gpu_level_zero::apply_fan`) in the `"{fan} RPM"` format
/// every `Fan Speed` writer shares; and the memory clock is written as the
/// bare-`MHz` `clock_memory_current` the `all_smi_gpu_clock_memory_current_mhz`
/// gauge reads. It writes no `Current Link` and no `Memory Clock` key: both
/// churned the `all_smi_gpu_info` label set on every idle-to-load
/// transition, and their readings now travel as dedicated series instead.
///
/// Device-free on purpose, like `clamp_fan_rpm` above: taking plain
/// `Option` values is what makes it testable without an amdgpu device.
fn insert_sensor_details(
    detail: &mut HashMap<String, String>,
    current_link: Option<(u8, u8)>,
    fan_rpm: Option<u32>,
    mclk: Option<u32>,
) -> Option<u32> {
    all_smi::device::readers::detail_keys::insert_pcie_details(
        detail,
        current_link.map(|(link_gen, _)| u32::from(link_gen)),
        current_link.map(|(_, link_width)| u32::from(link_width)),
        None,
        None,
    );
    let fan_speed_rpm = clamp_fan_rpm(fan_rpm);
    if let Some(fan) = fan_speed_rpm {
        detail.insert(
            all_smi::device::readers::detail_keys::FAN_SPEED_DETAIL_KEY.to_string(),
            format!("{fan} RPM"),
        );
    }
    if let Some(mclk) = mclk {
        detail.insert(
            all_smi::device::readers::detail_keys::CLOCK_MEMORY_CURRENT_DETAIL_KEY.to_string(),
            mclk.to_string(),
        );
    }
    fan_speed_rpm
}

/// Per-device state that needs to be cached
///
/// # Thread Safety
///
/// The `vram_usage` field is protected by a `Mutex` to ensure thread-safe access
/// across multiple concurrent readers. The VramUsage struct from libamdgpu_top
/// maintains internal state that must be updated atomically.
///
/// ## Synchronization Guarantees
/// - All reads and writes to `vram_usage` are serialized through the mutex
/// - The mutex ensures memory ordering: all writes before unlock are visible after lock
/// - No data races can occur as long as all access goes through the mutex
///
/// ## Mutex Poisoning Recovery
/// If a thread panics while holding the mutex lock, the mutex becomes "poisoned"
/// to prevent other threads from observing potentially inconsistent state.
/// We handle this by:
/// 1. Detecting the poisoned state
/// 2. Attempting to recover with fresh data from the driver
/// 3. Clearing the poison, so that the recovery runs once per panic
/// 4. Skipping the device for this reading if no fresh data is available
///
/// ## Performance Considerations
/// - Mutex contention is minimal as updates are quick (microseconds)
/// - Each device has its own mutex, preventing global bottlenecks
/// - The lock is held only during the VramUsage update operations
struct AmdGpuDevice {
    device_path: DevicePath,
    device_handle: DeviceHandle,
    vram_usage: Mutex<VramUsage>, // Protected by mutex for thread-safe updates
    static_info: OnceLock<DeviceStaticInfo>, // Cached static device information
}

pub struct AmdGpuReader {
    devices: Vec<AmdGpuDevice>,
    /// Cached ROCm version (fetched only once, shared across all devices)
    rocm_version: OnceLock<Option<String>>,
}

fn open_read_write(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
}

/// Run `read` for every card and keep the results. A card on which it panics
/// is left out with a warning, so that one failing card does not hide the
/// others.
fn for_each_card<C, T>(
    cards: impl IntoIterator<Item = C>,
    name: impl Fn(&C) -> String,
    read: impl Fn(C) -> Option<T>,
) -> Vec<T> {
    cards
        .into_iter()
        .filter_map(|card| {
            let name = name(&card);
            catch_unwind(AssertUnwindSafe(|| read(card))).unwrap_or_else(|_| {
                warn_throttled("amd.card_panic", || {
                    format!("Warning: Skipping AMD GPU {name}: reading it panicked")
                });
                None
            })
        })
        .collect()
}

/// Replace the value of a poisoned mutex, and clear the poison so that the
/// next lock is an ordinary one.
fn replace_poisoned<'a, T>(
    mutex: &'a Mutex<T>,
    poisoned: PoisonError<MutexGuard<'a, T>>,
    fresh: T,
) -> MutexGuard<'a, T> {
    let mut guard = poisoned.into_inner();
    *guard = fresh;
    mutex.clear_poison();
    guard
}

impl Default for AmdGpuReader {
    fn default() -> Self {
        Self::new()
    }
}

impl AmdGpuReader {
    pub fn new() -> Self {
        // Check if we have permission to access AMD GPU devices
        // This prevents panic from libamdgpu_top when running without sudo
        // If no permission, silently return empty device list
        // The main program will handle showing sudo message before TUI starts
        if !Self::check_amd_gpu_permissions() {
            return Self {
                devices: Vec::new(),
                rocm_version: OnceLock::new(),
            };
        }

        let device_path_list = DevicePath::get_device_path_list();

        // Add device count validation to prevent unbounded growth
        const MAX_DEVICES: usize = 256;
        let device_paths_to_process: Vec<_> =
            device_path_list.into_iter().take(MAX_DEVICES).collect();

        let devices = for_each_card(
            device_paths_to_process,
            |device_path| device_path.pci.to_string(),
            Self::open_card,
        );

        Self {
            devices,
            rocm_version: OnceLock::new(),
        }
    }

    /// Open one card. `None`, with a warning, when that is not possible.
    fn open_card(device_path: DevicePath) -> Option<AmdGpuDevice> {
        let pci = device_path.pci;
        // `init` panics when it cannot open the render node, for example in a
        // container that was given only some of them.
        if let Err(e) = open_read_write(&device_path.render) {
            eprintln!(
                "Warning: Skipping AMD GPU {pci}: cannot open {}: {e}",
                device_path.render.display()
            );
            return None;
        }
        let device_handle = device_path
            .init()
            .inspect_err(|e| eprintln!("Warning: Failed to initialize AMD GPU {pci}: {e}"))
            .ok()?;
        // Initial memory_info to create VramUsage
        let memory_info = device_handle
            .memory_info()
            .inspect_err(|e| {
                eprintln!("Warning: Failed to get memory info for AMD GPU {pci}: {e}");
            })
            .ok()?;
        Some(AmdGpuDevice {
            device_path,
            device_handle,
            vram_usage: Mutex::new(VramUsage::new(&memory_info)),
            static_info: OnceLock::new(),
        })
    }

    /// Get cached ROCm version, initializing if needed
    fn get_rocm_version(&self) -> Option<String> {
        self.rocm_version
            .get_or_init(|| {
                // librocm-core first; libamdgpu_top only knows the pre-7.x
                // `<root>/.info/version` file, which ROCm 7.x no longer ships.
                all_smi::device::readers::amd_rocm::detect_rocm_version()
                    .map(|rocm| rocm.version)
                    .or_else(libamdgpu_top::get_rocm_version)
            })
            .clone()
    }

    /// Get cached static device info for a device, initializing if needed
    fn get_device_static_info<'a>(&self, device: &'a AmdGpuDevice) -> &'a DeviceStaticInfo {
        device
            .static_info
            .get_or_init(|| {
                // Fetch static device information once
                let ext_info = device.device_handle.device_info().ok();
                let memory_info = device.device_handle.memory_info().ok();

                let (device_name, mut detail) = if let (Some(ext), Some(mem)) =
                    (ext_info.as_ref(), memory_info.as_ref())
                {
                    let sensors = libamdgpu_top::stat::Sensors::new(
                        &device.device_handle,
                        &device.device_path.pci,
                        ext,
                    );

                    let app_device_info = AppDeviceInfo::new(
                        &device.device_handle,
                        ext,
                        mem,
                        &sensors,
                        &device.device_path,
                    );

                    let mut builder = DetailBuilder::new()
                        .insert("Device Name", &app_device_info.marketing_name)
                        .insert("PCI Bus", app_device_info.pci_bus.to_string());

                    // Add ROCm version
                    if let Some(ref ver) = self.get_rocm_version() {
                        builder = builder
                            .insert("ROCm Version", ver)
                            .insert("lib_name", "ROCm")
                            .insert("lib_version", ver);
                    }

                    let mut detail = builder.build();

                    // Add device details
                    detail.insert(
                        "Device ID".to_string(),
                        format!("{:#06x}", ext.device_id()),
                    );
                    detail.insert(
                        "Revision ID".to_string(),
                        format!("{:#04x}", ext.pci_rev_id()),
                    );
                    detail.insert(
                        "ASIC Name".to_string(),
                        app_device_info.asic_name.to_string(),
                    );

                    if let Some(ref vbios) = app_device_info.vbios {
                        detail.insert("VBIOS Version".to_string(), vbios.ver.clone());
                        detail.insert("VBIOS Date".to_string(), vbios.date.clone());
                    }

                    if let Some(ref cap) = app_device_info.power_cap {
                        detail.insert("Power Cap".to_string(), format!("{} W", cap.current));
                        detail.insert("Power Cap (Min)".to_string(), format!("{} W", cap.min));
                        detail.insert("Power Cap (Max)".to_string(), format!("{} W", cap.max));
                    }

                    if let Some(link) = app_device_info.max_gpu_link {
                        detail.insert(
                            "Max GPU Link".to_string(),
                            format!("Gen{} x{}", link.r#gen, link.width),
                        );
                    }

                    if let Some(link) = app_device_info.max_system_link {
                        detail.insert(
                            "Max System Link".to_string(),
                            format!("Gen{} x{}", link.r#gen, link.width),
                        );
                    }

                    if let Some(min_dpm_link) = app_device_info.min_dpm_link {
                        detail.insert(
                            "Min DPM Link".to_string(),
                            format!("Gen{} x{}", min_dpm_link.r#gen, min_dpm_link.width),
                        );
                    }

                    if let Some(max_dpm_link) = app_device_info.max_dpm_link {
                        detail.insert(
                            "Max DPM Link".to_string(),
                            format!("Gen{} x{}", max_dpm_link.r#gen, max_dpm_link.width),
                        );
                    }

                    (app_device_info.marketing_name, detail)
                } else {
                    (String::from("Unknown GPU"), HashMap::new())
                };

                // Get driver version
                match device.device_handle.get_drm_version_struct() {
                    Ok(drm) => {
                        if drm.version_major >= 0
                            && drm.version_major <= MAX_VERSION_COMPONENT
                            && drm.version_minor >= 0
                            && drm.version_minor <= MAX_VERSION_COMPONENT
                            && drm.version_patchlevel >= 0
                            && drm.version_patchlevel <= MAX_VERSION_COMPONENT
                        {
                            let ver = format!(
                                "{}.{}.{}",
                                drm.version_major, drm.version_minor, drm.version_patchlevel
                            );
                            detail.insert("Driver Version".to_string(), ver);
                        } else {
                            eprintln!(
                                "Warning: Invalid driver version components detected: {}.{}.{} for device {}",
                                drm.version_major, drm.version_minor, drm.version_patchlevel,
                                device.device_path.pci
                            );
                        }
                    }
                    Err(e) => {
                        eprintln!(
                            "Warning: Failed to get driver version for device {}: {e}",
                            device.device_path.pci
                        );
                    }
                };

                DeviceStaticInfo::with_details(device_name, None, detail)
            })
    }

    /// Check if we have permission to access AMD GPU devices
    /// Returns false if /dev/dri devices are not accessible
    fn check_amd_gpu_permissions() -> bool {
        use std::fs;

        // Check if /dev/dri directory exists and is accessible
        let dri_path = std::path::Path::new("/dev/dri");
        if !dri_path.exists() {
            return false;
        }

        // Try to read the directory to check permissions
        match fs::read_dir(dri_path) {
            Ok(entries) => {
                // Check if we can read at least one render or card device
                for entry in entries.flatten() {
                    let path = entry.path();
                    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");

                    // Check card or render devices
                    if file_name.starts_with("card") || file_name.starts_with("render") {
                        // Check if we have read/write permissions
                        // For root: always has access
                        // SAFETY: libc::geteuid() is always safe to call - it's a simple
                        // system call that reads the effective user ID from the kernel.
                        // It cannot fail and doesn't access any memory we provide.
                        if unsafe { libc::geteuid() } == 0 {
                            return true; // Root always has access
                        }

                        // For non-root, check if we can actually open the device
                        if let Ok(_file) = fs::OpenOptions::new().read(true).write(true).open(&path)
                        {
                            return true; // We have access
                        }
                    }
                }
                false // No accessible devices found
            }
            Err(_) => false, // Cannot read /dev/dri directory
        }
    }
}

include!("reader/gpu_reader.rs");
include!("reader/tests.rs");
