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

use crate::device::GpuReader;
use crate::device::common::constants::FURIOSA_HBM3_MEMORY_BYTES;
use crate::device::common::parsers::{
    parse_device_id, parse_frequency_mhz, parse_memory_mb_to_bytes, parse_power, parse_temperature,
};
use crate::device::common::tool_path::FURIOSA_SMI;
use crate::device::common::warn_throttled;
use crate::device::readers::common_cache::{
    COALESCE_WINDOW, CoalescedSlot, DetailBuilder, DeviceStaticInfo, RetryGate,
};
use crate::device::readers::detail_keys::{MAX_PE_UTILIZATION_ENTRIES, pe_utilization_detail_key};
use crate::device::types::{GpuInfo, ProcessInfo};
use crate::utils::get_hostname;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::OnceLock;

// Import furiosa-smi-rs if available on Linux
#[cfg(all(target_os = "linux", feature = "furiosa-smi-rs"))]
use furiosa_smi_rs::list_devices;

/// Collection method for Furiosa NPU metrics
#[derive(Debug, Clone, Copy)]
pub enum CollectionMethod {
    /// Use furiosa-smi command-line tool
    // Constructed by the tests and when the furiosa-smi-rs backend is absent.
    #[cfg_attr(
        all(target_os = "linux", feature = "furiosa-smi-rs", not(test)),
        allow(dead_code)
    )]
    FuriosaSmi,
    /// Use furiosa-smi-rs crate
    // Constructed only when the furiosa-smi-rs backend is compiled in.
    #[cfg_attr(
        not(all(target_os = "linux", feature = "furiosa-smi-rs")),
        allow(dead_code)
    )]
    FuriosaSmiRs,
}

/// JSON structures for furiosa-smi outputs
/// Supports both legacy (Warboy) format with --output flag
/// and RNGD format with --format flag
#[derive(Debug, Deserialize)]
struct FuriosaSmiInfoJson {
    arch: String,
    dev_name: String,
    device_uuid: String,
    device_sn: String,
    firmware: String,
    /// Warboy has pert version, RNGD omits this field
    #[serde(default)]
    pert: String,
    temperature: String,
    power: String,
    core_clock: String,
    governor: String,
    pci_bdf: String,
    pci_dev: String,
}

#[derive(Debug, Deserialize)]
struct FuriosaSmiStatusJson {
    device: String,
    /// RNGD provides per-device memory info
    #[serde(default)]
    memory: Option<FuriosaStatusMemory>,
    pe_utilizations: Vec<FuriosaPeUtilization>,
}

/// Memory info from RNGD status output
///
/// furiosa-smi 2026.x puts `used_size` / `total_size` directly under `memory`;
/// older output nests them under a `DRAM` object. Both are accepted.
#[derive(Debug, Deserialize)]
struct FuriosaStatusMemory {
    #[serde(default, deserialize_with = "lenient_byte_size")]
    used_size: Option<u64>,
    #[serde(default, deserialize_with = "lenient_byte_size")]
    total_size: Option<u64>,
    #[serde(default, alias = "DRAM")]
    dram: Option<FuriosaDramInfo>,
}

/// Read an optional byte count without letting an unexpected value type fail
/// the whole status list: a non-negative integer or a finite non-negative
/// float (truncated) is accepted, anything else becomes `None`.
fn lenient_byte_size<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|v| {
        v.as_u64().or_else(|| {
            v.as_f64()
                .filter(|f| f.is_finite() && *f >= 0.0 && *f <= u64::MAX as f64)
                .map(|f| f as u64)
        })
    }))
}

impl FuriosaStatusMemory {
    /// Resolve `(used, total)` bytes: flat fields first, then the nested
    /// `DRAM` object. Returns `None` when neither layout carried any size.
    fn sizes(&self) -> Option<(u64, u64)> {
        let used = self.used_size.or(self.dram.as_ref().map(|d| d.used_size));
        let total = self.total_size.or(self.dram.as_ref().map(|d| d.total_size));
        if used.is_none() && total.is_none() {
            return None;
        }
        Some((
            used.unwrap_or(0),
            total.unwrap_or(FURIOSA_HBM3_MEMORY_BYTES),
        ))
    }
}

#[derive(Debug, Deserialize)]
struct FuriosaDramInfo {
    used_size: u64,
    total_size: u64,
}

#[derive(Debug, Deserialize)]
struct FuriosaPeUtilization {
    /// PE core index (RNGD). Absent on layouts that do not report it, and
    /// `None` when it is not a non-negative integer; the entry's position in
    /// the list stands in for it then.
    #[serde(default, deserialize_with = "lenient_pe_core")]
    pe_core: Option<u32>,
    /// Warboy uses "utilization", RNGD uses "pe_utilization"
    #[serde(alias = "pe_utilization")]
    utilization: f64,
}

/// Read an optional PE core index without letting an unexpected value type
/// fail the whole status list: a non-negative integer that fits `u32` is
/// accepted, anything else (a string, a negative or fractional number)
/// becomes `None`.
fn lenient_pe_core<'de, D>(deserializer: D) -> Result<Option<u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value
        .and_then(|v| v.as_u64())
        .and_then(|core| u32::try_from(core).ok()))
}

/// Card utilization as the mean of the per-PE readings.
///
/// Non-finite readings are ignored and each finite reading is clamped to
/// `0.0..=100.0` first, the same rule the per-PE detail keys use, so the card
/// value stays in range and equals the mean of the displayed per-PE values.
/// `0.0` when no finite reading remains.
/// Both collection paths report the card through this function, so a card
/// reads the same whichever backend sampled it.
pub(crate) fn mean_pe_utilization(values: impl IntoIterator<Item = f64>) -> f64 {
    let (sum, count) = values
        .into_iter()
        .filter(|v| v.is_finite())
        .fold((0.0, 0usize), |(sum, count), v| {
            (sum + v.clamp(0.0, 100.0), count + 1)
        });
    if count == 0 { 0.0 } else { sum / count as f64 }
}

/// Write one `pe_utilization_<core>` entry per PE into `detail`.
///
/// Shared by the CLI and furiosa-smi-rs paths so both fill the same keys:
/// non-finite readings and cores at or above
/// [`MAX_PE_UTILIZATION_ENTRIES`] are skipped, values are clamped to
/// `0.0..=100.0` and written with two decimals, and a repeated core keeps
/// the later reading.
fn insert_pe_utilization_details(
    detail: &mut HashMap<String, String>,
    pes: impl IntoIterator<Item = (u32, f64)>,
) {
    for (core, pct) in pes {
        if !pct.is_finite() || core as usize >= MAX_PE_UTILIZATION_ENTRIES {
            continue;
        }
        let pct = pct.clamp(0.0, 100.0);
        detail.insert(pe_utilization_detail_key(core), format!("{pct:.2}"));
    }
}

/// The `(core, percent)` pairs of one `furiosa-smi status` entry, with the
/// list position standing in for a missing `pe_core`.
fn cli_pe_pairs(pes: &[FuriosaPeUtilization]) -> impl Iterator<Item = (u32, f64)> + '_ {
    pes.iter().enumerate().filter_map(|(position, pe)| {
        let core = pe.pe_core.or_else(|| u32::try_from(position).ok())?;
        Some((core, pe.utilization))
    })
}

#[derive(Debug, Deserialize)]
struct FuriosaPsOutputJson {
    /// Warboy uses "npu", RNGD uses "dev_name"
    #[serde(alias = "dev_name")]
    npu: String,
    pid: u32,
    /// Warboy uses "cmd", RNGD uses "cmdline"
    #[serde(alias = "cmdline")]
    cmd: String,
    /// Warboy has memory field, RNGD omits it
    #[serde(default)]
    memory: String,
}

/// Runs one `furiosa-smi <subcommand>` with JSON output and returns its
/// stdout (empty when there is nothing to list), or `None` when the run failed.
type SmiRunner = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// How long a failed re-enumeration of the devices is remembered (`furiosa`
/// feature). Enumerating creates a new device observer, so a device that
/// keeps erroring triggers it at most once per interval.
#[cfg(all(target_os = "linux", feature = "furiosa-smi-rs"))]
const DEVICE_REENUMERATE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// One enumerated device with the identity read from it at enumeration time
/// (`furiosa` feature).
#[cfg(all(target_os = "linux", feature = "furiosa-smi-rs"))]
struct RsDevice {
    device: furiosa_smi_rs::Device,
    static_info: DeviceStaticInfo,
}

/// The cached device list of the `furiosa` feature path.
#[cfg(all(target_os = "linux", feature = "furiosa-smi-rs"))]
#[derive(Default)]
struct RsDeviceCache {
    devices: Option<std::sync::Arc<Vec<RsDevice>>>,
    /// Set when a per-device call failed; the list is enumerated again once
    /// the gate allows it.
    stale: bool,
}

pub struct FuriosaNpuReader {
    collection_method: CollectionMethod,
    /// Cached static device information per device index (CLI method)
    device_static_info_cli: OnceLock<HashMap<String, DeviceStaticInfo>>,
    /// This tick's parsed `furiosa-smi info`, so a repeated `get_gpu_info`
    /// within the window does not spawn again (CLI method).
    info_cli: CoalescedSlot<Vec<FuriosaSmiInfoJson>>,
    /// This tick's parsed `furiosa-smi status` (CLI method).
    status_cli: CoalescedSlot<Vec<FuriosaSmiStatusJson>>,
    /// Runs `furiosa-smi`; replaced by a counting fake in tests.
    smi_runner: SmiRunner,
    /// Hold a subcommand back after it failed. One gate each, so that one the
    /// installed version does not support cannot silence the others.
    status_gate: RetryGate,
    info_gate: RetryGate,
    ps_gate: RetryGate,
    /// Devices and their static identity, enumerated once (RS method).
    /// `list_devices()` builds a new device observer on every call, so the
    /// handles are kept instead of being fetched each tick.
    #[cfg(all(target_os = "linux", feature = "furiosa-smi-rs"))]
    devices_rs: std::sync::Mutex<RsDeviceCache>,
    /// Limits re-enumeration to once per [`DEVICE_REENUMERATE_INTERVAL`].
    #[cfg(all(target_os = "linux", feature = "furiosa-smi-rs"))]
    reenumerate_gate: RetryGate,
}

impl Default for FuriosaNpuReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FuriosaNpuReader {
    pub fn new() -> Self {
        Self::with_smi_runner(Box::new(furiosa_smi_json))
    }

    fn with_smi_runner(smi_runner: SmiRunner) -> Self {
        // Determine which collection method to use
        #[cfg(all(target_os = "linux", feature = "furiosa-smi-rs"))]
        let collection_method = CollectionMethod::FuriosaSmiRs;

        #[cfg(not(all(target_os = "linux", feature = "furiosa-smi-rs")))]
        let collection_method = CollectionMethod::FuriosaSmi;

        Self {
            collection_method,
            device_static_info_cli: OnceLock::new(),
            info_cli: CoalescedSlot::new(),
            status_cli: CoalescedSlot::new(),
            smi_runner,
            status_gate: RetryGate::new(),
            info_gate: RetryGate::new(),
            ps_gate: RetryGate::new(),
            #[cfg(all(target_os = "linux", feature = "furiosa-smi-rs"))]
            devices_rs: std::sync::Mutex::new(RsDeviceCache::default()),
            #[cfg(all(target_os = "linux", feature = "furiosa-smi-rs"))]
            reenumerate_gate: RetryGate::new(),
        }
    }

    /// Cached static device info for the CLI method, built from an already
    /// parsed `furiosa-smi info` so the first tick does not run it twice.
    ///
    /// Returns `None` until an `info` result with at least one device has
    /// been seen. An empty map is never committed to the cache: caching it
    /// after one failed or empty first `info` would hide every device for
    /// the rest of the process.
    fn get_device_static_info_cli(
        &self,
        devices: &[FuriosaSmiInfoJson],
    ) -> Option<&HashMap<String, DeviceStaticInfo>> {
        if let Some(cached) = self.device_static_info_cli.get() {
            return Some(cached);
        }
        let device_info_map = build_static_info_cli(devices);
        if device_info_map.is_empty() {
            return None;
        }
        Some(self.device_static_info_cli.get_or_init(|| device_info_map))
    }

    /// The enumerated devices of the RS method.
    ///
    /// Enumerates on the first call, and again when a per-device call has
    /// failed since (see [`Self::mark_devices_rs_stale`]), at most once per
    /// [`DEVICE_REENUMERATE_INTERVAL`]. A failed enumeration keeps the list
    /// already held.
    #[cfg(all(target_os = "linux", feature = "furiosa-smi-rs"))]
    fn get_devices_rs(&self, now: std::time::Instant) -> Option<std::sync::Arc<Vec<RsDevice>>> {
        let mut cache = self.devices_rs.lock().unwrap_or_else(|e| e.into_inner());
        let wanted = cache.devices.is_none() || cache.stale;
        if wanted && !self.reenumerate_gate.is_blocked(now) {
            // Whatever the outcome, do not enumerate again within the interval.
            self.reenumerate_gate.fail(now, DEVICE_REENUMERATE_INTERVAL);
            if let Some(devices) = enumerate_devices_rs() {
                cache.devices = Some(std::sync::Arc::new(devices));
                cache.stale = false;
            }
        }
        cache.devices.clone()
    }

    /// Note that a per-device call failed, so the handles may be outdated.
    #[cfg(all(target_os = "linux", feature = "furiosa-smi-rs"))]
    fn mark_devices_rs_stale(&self) {
        self.devices_rs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stale = true;
    }

    /// Get NPU info based on collection method
    fn get_npu_info_internal(&self) -> Vec<GpuInfo> {
        match self.collection_method {
            #[cfg(all(target_os = "linux", feature = "furiosa-smi-rs"))]
            CollectionMethod::FuriosaSmiRs => self.get_npu_info_rs(),
            _ => self.get_npu_info_cli(),
        }
    }

    /// Get NPU info using furiosa-smi-rs crate
    #[cfg(all(target_os = "linux", feature = "furiosa-smi-rs"))]
    fn get_npu_info_rs(&self) -> Vec<GpuInfo> {
        let Some(devices) = self.get_devices_rs(std::time::Instant::now()) else {
            return Vec::new();
        };

        let time = jiff::ZonedDateTime::now()
            .strftime("%Y-%m-%d %H:%M:%S")
            .to_string();
        let hostname = get_hostname();

        let mut any_failed = false;
        let rows = devices
            .iter()
            .filter_map(|entry| {
                // Dynamic performance metrics only; identity is cached.
                let row = (|| {
                    let device = &entry.device;
                    let utilization = device.core_utilization().ok()?;
                    let temperature = device.device_temperature().ok()?;
                    let power = device.power_consumption().ok()?;
                    let governor = device.governor_profile().ok()?;
                    let core_freq = device.core_frequency().ok()?;

                    create_gpu_info_from_device_2025_cached(
                        &entry.static_info,
                        &utilization,
                        &temperature,
                        &power,
                        &governor,
                        &core_freq,
                        &time,
                        &hostname,
                    )
                })();
                any_failed |= row.is_none();
                row
            })
            .collect();
        if any_failed {
            self.mark_devices_rs_stale();
        }
        rows
    }

    /// Get NPU info using furiosa-smi command
    fn get_npu_info_cli(&self) -> Vec<GpuInfo> {
        // Get status for utilization and memory (dynamic data)
        let Some(status_list) = self.status_cli.get_or_fetch(COALESCE_WINDOW, || {
            let stdout = self.status_gate.run_cli(|| (self.smi_runner)("status"))?;
            // Without a status the rows would read as idle cards.
            if stdout.trim().is_empty() {
                return None;
            }
            Some(serde_json::from_str::<Vec<FuriosaSmiStatusJson>>(&stdout).unwrap_or_default())
        }) else {
            return Vec::new();
        };

        // `info` carries the dynamic fields (temperature, power, frequency,
        // governor) and, on the first tick, the static identity as well.
        let Some(devices) = self.info_cli.get_or_fetch(COALESCE_WINDOW, || {
            let stdout = self.info_gate.run_cli(|| (self.smi_runner)("info"))?;
            serde_json::from_str::<Vec<FuriosaSmiInfoJson>>(&stdout).ok()
        }) else {
            return Vec::new();
        };

        let Some(static_info_map) = self.get_device_static_info_cli(&devices) else {
            return Vec::new();
        };

        let time = jiff::ZonedDateTime::now()
            .strftime("%Y-%m-%d %H:%M:%S")
            .to_string();
        let hostname = get_hostname();

        devices
            .iter()
            .filter_map(|device| {
                // Use dev_name (e.g., "npu0") as the lookup key
                let static_info = static_info_map.get(&device.dev_name)?;
                // Match status by device field (RNGD) which also uses dev_name format
                let status = status_list.iter().find(|s| s.device == device.dev_name);
                create_gpu_info_from_cli_cached(static_info, device, status, &time, &hostname)
            })
            .collect()
    }

    /// Get process info using furiosa-smi ps
    fn get_process_info_internal(&self) -> Vec<ProcessInfo> {
        let stdout = match self.ps_gate.run_cli(|| (self.smi_runner)("ps")) {
            Some(stdout) => stdout,
            None => return Vec::new(),
        };

        let processes: Vec<FuriosaPsOutputJson> = match serde_json::from_str(&stdout) {
            Ok(procs) => procs,
            Err(_) => return Vec::new(),
        };

        processes
            .into_iter()
            .map(|proc| create_process_info_from_ps(&proc))
            .collect()
    }
}

impl GpuReader for FuriosaNpuReader {
    fn get_gpu_info(&self) -> Vec<GpuInfo> {
        self.get_npu_info_internal()
    }

    fn get_process_info(&self) -> Vec<ProcessInfo> {
        self.get_process_info_internal()
    }
}

// Helper functions

/// Static identity per `dev_name` from one parsed `furiosa-smi info`.
fn build_static_info_cli(devices: &[FuriosaSmiInfoJson]) -> HashMap<String, DeviceStaticInfo> {
    // Use common MAX_DEVICES constant
    const MAX_DEVICES: usize = crate::device::readers::common_cache::MAX_DEVICES;
    let mut device_info_map = HashMap::new();

    for device in devices.iter().take(MAX_DEVICES) {
        // Build detail HashMap using DetailBuilder
        let mut builder = DetailBuilder::new()
            .insert("serial_number", &device.device_sn)
            .insert("firmware_version", &device.firmware)
            .insert("pci_bdf", &device.pci_bdf)
            .insert("pci_dev", &device.pci_dev)
            .insert("architecture", device.arch.to_uppercase())
            .insert("core_count", "8")
            .insert("pe_count", "64K")
            .insert("memory_bandwidth", "1.63TB/s")
            .insert("on_chip_sram", "256MB");

        // Only add pert_version if available (Warboy has it, RNGD may not)
        if !device.pert.is_empty() {
            builder = builder
                .insert("pert_version", &device.pert)
                .insert_lib_info("PERT", Some(&device.pert));
        }

        let static_info = DeviceStaticInfo::with_details(
            format!("Furiosa {}", device.arch.to_uppercase()),
            Some(device.device_uuid.clone()),
            builder.build(),
        );

        // Use dev_name as key (e.g., "npu0") for both Warboy and RNGD
        device_info_map.insert(device.dev_name.clone(), static_info);
    }

    device_info_map
}

/// Enumerate the devices and read each one's static identity (RS method).
///
/// `None` when enumeration fails or yields no usable device, so the caller
/// keeps whatever list it already holds. A device whose `device_info()`
/// fails is left out, as it was when identity was read on every tick.
#[cfg(all(target_os = "linux", feature = "furiosa-smi-rs"))]
fn enumerate_devices_rs() -> Option<Vec<RsDevice>> {
    // Use common MAX_DEVICES constant
    const MAX_DEVICES: usize = crate::device::readers::common_cache::MAX_DEVICES;

    let devices: Vec<RsDevice> = list_devices()
        .ok()?
        .into_iter()
        .take(MAX_DEVICES)
        .filter_map(|device| {
            let info = device.device_info().ok()?;
            // Build detail HashMap using DetailBuilder
            let detail = DetailBuilder::new()
                .insert("serial_number", info.serial())
                .insert("firmware_version", info.firmware_version().to_string())
                .insert("architecture", format!("{:?}", info.arch()))
                .insert("core_count", info.core_num().to_string())
                .insert("bdf", info.bdf())
                .insert("numa_node", info.numa_node().to_string())
                // Add unified AI acceleration library labels
                .insert_lib_info("PERT", Some(&info.pert_version().to_string()))
                .build();
            let static_info = DeviceStaticInfo::with_details(
                format!("Furiosa {:?}", info.arch()),
                Some(info.uuid()),
                detail,
            );
            Some(RsDevice {
                device,
                static_info,
            })
        })
        .collect();
    (!devices.is_empty()).then_some(devices)
}

/// Cached JSON flag: "--format" for RNGD, "--output" for Warboy.
/// Set by the first call that produced output with it.
static FURIOSA_JSON_FLAG: OnceLock<&'static str> = OnceLock::new();

/// Run furiosa-smi subcommand with JSON output, or `None` when it failed.
/// Output may be empty: the tool ran and had nothing to list.
///
/// Auto-detects and caches the correct flag. The probe's own output is
/// returned, so detecting costs no extra run.
fn furiosa_smi_json(subcommand: &str) -> Option<String> {
    let run = |flag: &str| {
        let output = FURIOSA_SMI.execute(&[subcommand, flag, "json"]).ok()?;
        (output.status == 0).then_some(output.stdout)
    };
    if let Some(flag) = FURIOSA_JSON_FLAG.get() {
        return run(flag);
    }
    let (flag, stdout) = probe_json_flag(run);
    if let Some(flag) = flag {
        let _ = FURIOSA_JSON_FLAG.set(flag);
    }
    stdout
}

/// Try `--format` (RNGD), then `--output` (Warboy). Returns the flag to keep
/// and the output to use.
///
/// Only output proves a flag. With none, the flag is left open and the next
/// call probes again: a failure may be transient, and keeping the wrong flag
/// would disable the reader for the rest of the process.
fn probe_json_flag(run: impl Fn(&str) -> Option<String>) -> (Option<&'static str>, Option<String>) {
    let mut empty_answer = None;
    for flag in ["--format", "--output"] {
        match run(flag) {
            Some(stdout) if !stdout.trim().is_empty() => return (Some(flag), Some(stdout)),
            Some(stdout) => empty_answer = Some(stdout),
            None => {}
        }
    }
    (None, empty_answer)
}

/// Create GpuInfo from CLI data using cached static info
fn create_gpu_info_from_cli_cached(
    static_info: &DeviceStaticInfo,
    device: &FuriosaSmiInfoJson,
    status: Option<&FuriosaSmiStatusJson>,
    time: &str,
    hostname: &str,
) -> Option<GpuInfo> {
    // Clone static detail and add dynamic governor field
    let mut detail = static_info.detail.clone();
    detail.insert("governor".to_string(), device.governor.clone());

    // Parse dynamic metrics only
    let temperature = parse_temperature(&device.temperature).unwrap_or_else(|| {
        warn_throttled("furiosa.temperature", || {
            format!("Failed to parse temperature: {}", device.temperature)
        });
        0
    });
    let power = parse_power(&device.power).unwrap_or_else(|| {
        warn_throttled("furiosa.power", || {
            format!("Failed to parse power: {}", device.power)
        });
        0.0
    });
    let frequency = parse_frequency_mhz(&device.core_clock).unwrap_or_else(|| {
        warn_throttled("furiosa.frequency", || {
            format!("Failed to parse frequency: {}", device.core_clock)
        });
        0
    });

    // Card utilization is the PE average, as on the furiosa-smi-rs path;
    // the per-PE readings ride along in `detail`.
    let pes = status.map_or(&[][..], |s| s.pe_utilizations.as_slice());
    let utilization = mean_pe_utilization(pes.iter().map(|pe| pe.utilization));
    insert_pe_utilization_details(&mut detail, cli_pe_pairs(pes));

    // Get memory from status (flat 2026.x layout or nested DRAM), fall back to constant
    let (used_memory, total_memory) = status
        .and_then(|s| s.memory.as_ref())
        .and_then(FuriosaStatusMemory::sizes)
        .unwrap_or((0, FURIOSA_HBM3_MEMORY_BYTES));

    Some(GpuInfo {
        uuid: static_info
            .uuid
            .clone()
            .unwrap_or_else(|| device.device_uuid.clone()),
        time: time.to_string(),
        name: static_info.name.clone(),
        device_type: "NPU".to_string(),
        host_id: hostname.to_string(),
        hostname: hostname.to_string(),
        instance: hostname.to_string(),
        utilization,
        ane_utilization: 0.0,
        dla_utilization: None,
        tensorcore_utilization: None,
        temperature,
        used_memory,
        total_memory,
        frequency,
        power_consumption: power,
        gpu_core_count: None,
        // Furiosa RNGD exposes temperature only; no NVML thermal threshold,
        // P-state, or NVIDIA hardware detail (NUMA/GSP/NvLink/GPM)
        // equivalents exist for this accelerator.
        temperature_threshold_slowdown: None,
        temperature_threshold_shutdown: None,
        temperature_threshold_max_operating: None,
        temperature_threshold_acoustic: None,
        performance_state: None,
        fan_speed_rpm: None,
        numa_node_id: None,
        gsp_firmware_mode: None,
        gsp_firmware_version: None,
        nvlink_remote_devices: Vec::new(),
        gpm_metrics: None,
        detail,
    })
}

/// Extract the first device name from an RNGD ps dev_name string.
/// RNGD format: "npu4:[0, 7], npu5:[0, 7], npu6:[0, 7], npu7:[0, 7]"
/// Legacy format: "npu0"
fn extract_first_device_name(dev_name: &str) -> &str {
    // Split on ':' to get the first device name prefix (e.g., "npu4" from "npu4:[0, 7], ...")
    // If no ':', the whole string is the device name (legacy format)
    dev_name.split(':').next().unwrap_or(dev_name).trim()
}

/// Helper to compute average PE utilization from CoreUtilization (RS API)
#[cfg(all(target_os = "linux", feature = "furiosa-smi-rs"))]
fn compute_avg_pe_utilization(pe_utils: &[furiosa_smi_rs::PeUtilization]) -> f64 {
    mean_pe_utilization(pe_utils.iter().map(|pe| pe.pe_usage_percentage()))
}

/// Helper to get the first PE frequency in MHz from CoreFrequency (RS API)
#[cfg(all(target_os = "linux", feature = "furiosa-smi-rs"))]
fn first_pe_frequency_mhz(core_freq: &furiosa_smi_rs::CoreFrequency) -> u32 {
    core_freq
        .pe_frequency()
        .first()
        .map(|pf| pf.frequency())
        .unwrap_or(0)
}

/// Create GpuInfo from RS API data using cached static info
///
/// The eight parameters are the cached static block plus the five dynamic
/// samples one poll produces. Bundling them into a struct would change the
/// polling shape, which is a separate refactor (issue #479).
#[cfg(all(target_os = "linux", feature = "furiosa-smi-rs"))]
#[allow(clippy::too_many_arguments)]
fn create_gpu_info_from_device_2025_cached(
    static_info: &DeviceStaticInfo,
    utilization: &furiosa_smi_rs::CoreUtilization,
    temperature: &furiosa_smi_rs::DeviceTemperature,
    power: &f64,
    governor: &furiosa_smi_rs::GovernorProfile,
    core_freq: &furiosa_smi_rs::CoreFrequency,
    time: &str,
    hostname: &str,
) -> Option<GpuInfo> {
    let freq_mhz = first_pe_frequency_mhz(core_freq);

    // Clone static detail and add dynamic fields
    let mut detail = static_info.detail.clone();
    detail.insert("governor".to_string(), format!("{governor}"));
    detail.insert("frequency".to_string(), format!("{freq_mhz}MHz"));

    let pe_utils = utilization.pe_utilization();
    let avg_util = compute_avg_pe_utilization(&pe_utils);
    insert_pe_utilization_details(
        &mut detail,
        pe_utils
            .iter()
            .map(|pe| (pe.core(), pe.pe_usage_percentage())),
    );

    // TODO: Get memory info - not directly available in 2025.3.0 API
    let (used_memory, total_memory) = (0u64, FURIOSA_HBM3_MEMORY_BYTES);

    // Extract core_num from static detail for gpu_core_count
    let gpu_core_count = detail.get("core_count").and_then(|s| s.parse::<u32>().ok());

    Some(GpuInfo {
        uuid: static_info.uuid.clone().unwrap_or_default(),
        time: time.to_string(),
        name: static_info.name.clone(),
        device_type: "NPU".to_string(),
        host_id: hostname.to_string(),
        hostname: hostname.to_string(),
        instance: hostname.to_string(),
        utilization: avg_util,
        ane_utilization: 0.0,
        dla_utilization: None,
        tensorcore_utilization: None,
        temperature: temperature.soc_peak() as u32,
        used_memory,
        total_memory,
        frequency: freq_mhz,
        power_consumption: *power,
        gpu_core_count,
        // Furiosa RNGD exposes temperature only; no NVML thermal threshold,
        // P-state, or NVIDIA hardware detail (NUMA/GSP/NvLink/GPM)
        // equivalents exist for this accelerator.
        temperature_threshold_slowdown: None,
        temperature_threshold_shutdown: None,
        temperature_threshold_max_operating: None,
        temperature_threshold_acoustic: None,
        performance_state: None,
        fan_speed_rpm: None,
        numa_node_id: None,
        gsp_firmware_mode: None,
        gsp_firmware_version: None,
        nvlink_remote_devices: Vec::new(),
        gpm_metrics: None,
        detail,
    })
}

fn create_process_info_from_ps(proc: &FuriosaPsOutputJson) -> ProcessInfo {
    // Extract the first device name from potentially complex RNGD format
    let first_device = extract_first_device_name(&proc.npu);
    let device_id = parse_device_id(first_device).unwrap_or_else(|| {
        warn_throttled("furiosa.device_id", || {
            format!("Failed to parse device ID: {}", proc.npu)
        });
        0
    });

    // Parse memory when available (Warboy provides it, RNGD does not)
    let used_memory = if proc.memory.is_empty() {
        0
    } else {
        parse_memory_mb_to_bytes(&proc.memory).unwrap_or(0)
    };

    ProcessInfo {
        device_id,
        device_uuid: proc.npu.clone(),
        pid: proc.pid,
        process_name: extract_process_name(&proc.cmd),
        used_memory,
        cpu_percent: 0.0,
        memory_percent: 0.0,
        memory_rss: 0,
        memory_vms: 0,
        user: String::new(),
        state: String::new(),
        start_time: String::new(),
        cpu_time: 0,
        command: proc.cmd.clone(),
        ppid: 0,
        threads: 0,
        uses_gpu: true,
        priority: 0,
        nice_value: 0,
        gpu_utilization: 0.0,
    }
}

fn extract_process_name(cmd: &str) -> String {
    cmd.split_whitespace()
        .next()
        .and_then(|path| path.split('/').next_back())
        .unwrap_or("unknown")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::readers::common_cache::CLI_INITIAL_BACKOFF;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    /// `furiosa-smi info --format json` for one RNGD, trimmed to the fields
    /// the reader deserializes.
    const INFO_JSON: &str = r#"[{"arch":"rngd","dev_name":"npu0",
        "device_uuid":"09512C86-0702-4303-8F43-434445434443",
        "device_sn":"RNGDXXXXXXXX","firmware":"2025.3.0","temperature":"39.50C",
        "power":"38.00 W","core_clock":"500 MHz","governor":"OnDemand",
        "pci_bdf":"0000:17:00.0","pci_dev":"507:0"}]"#;

    const STATUS_JSON: &str = r#"[{"arch":"rngd","device":"npu0","liveness":"alive",
        "pe_utilizations":[{"pe_core":0,"pe_utilization":12.5}]}]"#;

    /// furiosa-smi 2026.x `status`: flat memory sizes, no `liveness`.
    const STATUS_JSON_2026: &str = r#"[{"arch":"RNGD","device":"npu0",
        "memory":{"used_size":49628814848,"total_size":51002736640,"used_ratio":0.973},
        "pe_utilizations":[{"pe_core":0,"pe_occupancy":true,"pe_utilization":25.59},
        {"pe_core":1,"pe_occupancy":false,"pe_utilization":10.0}]}]"#;

    /// Older status shape with sizes nested under `memory.DRAM`.
    const STATUS_JSON_NESTED: &str = r#"[{"arch":"rngd","device":"npu0",
        "memory":{"DRAM":{"used_size":1000,"total_size":2000}},
        "pe_utilizations":[{"pe_core":0,"pe_utilization":12.5}]}]"#;

    type CallLog = Arc<Mutex<Vec<String>>>;

    /// A reader whose `furiosa-smi` is a fake that logs each subcommand and
    /// answers `info` from `info_answers` in order (the last one repeats).
    fn fake_reader(info_answers: Vec<Option<&'static str>>) -> (FuriosaNpuReader, CallLog) {
        fake_reader_with_status(info_answers, STATUS_JSON)
    }

    /// Like `fake_reader`, but `status` answers with `status_answer`.
    fn fake_reader_with_status(
        info_answers: Vec<Option<&'static str>>,
        status_answer: &'static str,
    ) -> (FuriosaNpuReader, CallLog) {
        let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&calls);
        let answers = Mutex::new(VecDeque::from(info_answers));
        let mut reader = FuriosaNpuReader::with_smi_runner(Box::new(move |subcommand: &str| {
            log.lock().unwrap().push(subcommand.to_string());
            match subcommand {
                "status" => Some(status_answer.to_string()),
                "info" => {
                    let mut answers = answers.lock().unwrap();
                    let answer = if answers.len() > 1 {
                        answers.pop_front().flatten()
                    } else {
                        answers.front().copied().flatten()
                    };
                    answer.map(str::to_string)
                }
                _ => None,
            }
        }));
        // These tests drive the CLI path whatever the build's default is.
        reader.collection_method = CollectionMethod::FuriosaSmi;
        (reader, calls)
    }

    /// Freeze both coalescing slots of `reader` at `now`.
    fn set_now(reader: &FuriosaNpuReader, now: std::time::Instant) {
        reader.info_cli.set_test_now(now);
        reader.status_cli.set_test_now(now);
    }

    fn count(calls: &CallLog, subcommand: &str) -> usize {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.as_str() == subcommand)
            .count()
    }

    #[test]
    fn status_2026_flat_memory_is_parsed_from_flat_fields() {
        let status: Vec<FuriosaSmiStatusJson> = serde_json::from_str(STATUS_JSON_2026).unwrap();
        let mem = status[0].memory.as_ref().unwrap();
        assert!(mem.dram.is_none());
        assert_eq!(mem.sizes(), Some((49_628_814_848, 51_002_736_640)));
        assert_ne!(mem.sizes().unwrap().1, FURIOSA_HBM3_MEMORY_BYTES);
        assert_eq!(status[0].pe_utilizations.len(), 2);
    }

    #[test]
    fn status_nested_dram_memory_still_parses() {
        let status: Vec<FuriosaSmiStatusJson> = serde_json::from_str(STATUS_JSON_NESTED).unwrap();
        assert_eq!(
            status[0].memory.as_ref().unwrap().sizes(),
            Some((1000, 2000))
        );
    }

    #[test]
    fn memory_sizes_prefer_flat_and_fill_gaps_sensibly() {
        let only_used: FuriosaStatusMemory = serde_json::from_str(r#"{"used_size":5}"#).unwrap();
        assert_eq!(only_used.sizes(), Some((5, FURIOSA_HBM3_MEMORY_BYTES)));
        let mixed: FuriosaStatusMemory =
            serde_json::from_str(r#"{"used_size":5,"DRAM":{"used_size":1,"total_size":9}}"#)
                .unwrap();
        assert_eq!(mixed.sizes(), Some((5, 9)));
        let empty: FuriosaStatusMemory = serde_json::from_str(r#"{"used_ratio":0.5}"#).unwrap();
        assert_eq!(empty.sizes(), None);
    }

    #[test]
    fn malformed_flat_memory_sizes_do_not_drop_the_status_list() {
        let json = r#"[{"arch":"RNGD","device":"npu0",
            "memory":{"used_size":"n/a","total_size":-1},
            "pe_utilizations":[{"pe_core":0,"pe_utilization":25.0}]},
            {"arch":"RNGD","device":"npu1",
            "memory":{"used_size":1024.0,"total_size":4096},
            "pe_utilizations":[{"pe_core":0,"pe_utilization":5.0}]}]"#;
        let status: Vec<FuriosaSmiStatusJson> = serde_json::from_str(json).unwrap();
        assert_eq!(status.len(), 2);
        assert_eq!(status[0].memory.as_ref().unwrap().sizes(), None);
        assert_eq!(status[0].pe_utilizations[0].utilization, 25.0);
        assert_eq!(
            status[1].memory.as_ref().unwrap().sizes(),
            Some((1024, 4096))
        );
    }

    #[test]
    fn get_gpu_info_reports_2026_flat_memory() {
        let (reader, _calls) = fake_reader_with_status(vec![Some(INFO_JSON)], STATUS_JSON_2026);
        let rows = reader.get_gpu_info();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].used_memory, 49_628_814_848);
        assert_eq!(rows[0].total_memory, 51_002_736_640);
        assert!(rows[0].utilization > 0.0);
    }

    #[test]
    fn get_gpu_info_reports_nested_dram_memory() {
        let (reader, _calls) = fake_reader_with_status(vec![Some(INFO_JSON)], STATUS_JSON_NESTED);
        let rows = reader.get_gpu_info();
        assert_eq!(rows[0].used_memory, 1000);
        assert_eq!(rows[0].total_memory, 2000);
    }

    #[test]
    fn first_tick_runs_info_once_and_status_once() {
        let (reader, calls) = fake_reader(vec![Some(INFO_JSON)]);

        let rows = reader.get_gpu_info();

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "Furiosa RNGD");
        assert_eq!(rows[0].uuid, "09512C86-0702-4303-8F43-434445434443");
        assert_eq!(rows[0].utilization, 12.5);
        assert_eq!(count(&calls, "info"), 1);
        assert_eq!(count(&calls, "status"), 1);
    }

    #[test]
    fn a_repeat_within_the_window_does_not_spawn_again() {
        let (reader, calls) = fake_reader(vec![Some(INFO_JSON)]);
        let t0 = std::time::Instant::now();

        set_now(&reader, t0);
        assert_eq!(reader.get_gpu_info().len(), 1);
        set_now(
            &reader,
            t0 + COALESCE_WINDOW - std::time::Duration::from_millis(1),
        );
        assert_eq!(reader.get_gpu_info().len(), 1);

        assert_eq!(count(&calls, "info"), 1);
        assert_eq!(count(&calls, "status"), 1);

        // The next tick spawns both again.
        set_now(&reader, t0 + COALESCE_WINDOW);
        assert_eq!(reader.get_gpu_info().len(), 1);
        assert_eq!(count(&calls, "info"), 2);
        assert_eq!(count(&calls, "status"), 2);
    }

    #[test]
    fn a_failed_first_info_does_not_hide_devices_for_good() {
        let (reader, calls) = fake_reader(vec![None, Some(INFO_JSON)]);
        // Both calls in one window: only the failed `info` is retried.
        let t0 = std::time::Instant::now();
        set_now(&reader, t0);
        reader.info_gate.set_test_now(t0);

        assert!(reader.get_gpu_info().is_empty());
        // The failed `info` cached neither a result nor an empty static map.
        assert!(reader.device_static_info_cli.get().is_none());

        // Retried once the back-off has passed.
        reader.info_gate.set_test_now(t0 + CLI_INITIAL_BACKOFF);
        let rows = reader.get_gpu_info();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "Furiosa RNGD");
        assert_eq!(count(&calls, "info"), 2);
        assert_eq!(count(&calls, "status"), 1);
    }

    #[test]
    fn a_failing_subcommand_is_not_run_again_inside_the_back_off() {
        let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&calls);
        let mut reader = FuriosaNpuReader::with_smi_runner(Box::new(move |subcommand: &str| {
            log.lock().unwrap().push(subcommand.to_string());
            None
        }));
        reader.collection_method = CollectionMethod::FuriosaSmi;

        for _ in 0..5 {
            assert!(reader.get_gpu_info().is_empty());
            assert!(reader.get_process_info().is_empty());
        }
        assert_eq!(count(&calls, "status"), 1);
        assert_eq!(count(&calls, "ps"), 1);
        // Without a status there is nothing to join `info` to.
        assert_eq!(count(&calls, "info"), 0);
    }

    #[test]
    fn each_subcommand_has_its_own_back_off() {
        // `info` and `status` answer, `ps` always fails.
        let (reader, calls) = fake_reader(vec![Some(INFO_JSON)]);
        let t0 = std::time::Instant::now();
        for tick in 0..3 {
            set_now(&reader, t0 + COALESCE_WINDOW * tick);
            assert!(reader.get_process_info().is_empty());
            assert_eq!(reader.get_gpu_info().len(), 1);
        }
        assert_eq!(count(&calls, "ps"), 1);
        assert_eq!(count(&calls, "info"), 3);
        assert_eq!(count(&calls, "status"), 3);
    }

    #[test]
    fn an_empty_process_list_is_not_backed_off() {
        for stdout in ["", "[]"] {
            let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
            let log = Arc::clone(&calls);
            let reader = FuriosaNpuReader::with_smi_runner(Box::new(move |subcommand: &str| {
                log.lock().unwrap().push(subcommand.to_string());
                Some(stdout.to_string())
            }));
            for _ in 0..3 {
                assert!(reader.get_process_info().is_empty());
            }
            assert_eq!(count(&calls, "ps"), 3, "{stdout:?}");
        }
    }

    #[test]
    fn a_blank_status_yields_no_rows_and_no_back_off() {
        let (reader, calls) = fake_reader_with_status(vec![Some(INFO_JSON)], " \n");
        let t0 = std::time::Instant::now();
        for tick in 1..=3 {
            set_now(&reader, t0 + COALESCE_WINDOW * tick);
            assert!(reader.get_gpu_info().is_empty());
            assert_eq!(count(&calls, "status"), tick as usize);
        }
    }

    #[test]
    fn two_failed_probes_leave_the_json_flag_open() {
        let failing = |_: &str| None;
        assert_eq!(probe_json_flag(failing), (None, None));
        // Status 0 without output proves neither flag, but is not a failure.
        let silent = |_: &str| Some(String::new());
        assert_eq!(probe_json_flag(silent), (None, Some(String::new())));
        // `--output` is kept only when it produced something.
        let warboy = |flag: &str| (flag == "--output").then(|| "[1]".to_string());
        assert_eq!(
            probe_json_flag(warboy),
            (Some("--output"), Some("[1]".to_string()))
        );
        let rngd = |_: &str| Some("[2]".to_string());
        assert_eq!(
            probe_json_flag(rngd),
            (Some("--format"), Some("[2]".to_string()))
        );
    }

    #[test]
    fn an_empty_first_info_is_not_cached_as_the_static_map() {
        let (reader, _calls) = fake_reader(vec![Some("[]"), Some(INFO_JSON)]);

        assert!(reader.get_gpu_info().is_empty());
        assert!(reader.device_static_info_cli.get().is_none());
    }

    fn status_with(pes: Vec<FuriosaPeUtilization>) -> FuriosaSmiStatusJson {
        FuriosaSmiStatusJson {
            device: "npu0".to_string(),
            memory: None,
            pe_utilizations: pes,
        }
    }

    fn pe(core: Option<u32>, utilization: f64) -> FuriosaPeUtilization {
        FuriosaPeUtilization {
            pe_core: core,
            utilization,
        }
    }

    /// Build one CLI row from `status` with the `INFO_JSON` device.
    fn cli_row(status: Option<&FuriosaSmiStatusJson>) -> GpuInfo {
        let devices: Vec<FuriosaSmiInfoJson> = serde_json::from_str(INFO_JSON).unwrap();
        let static_map = build_static_info_cli(&devices);
        create_gpu_info_from_cli_cached(&static_map["npu0"], &devices[0], status, "t", "host")
            .unwrap()
    }

    /// Issue #536: both paths report the card as the PE average. The CLI
    /// builder and `mean_pe_utilization` (which the furiosa-smi-rs wrapper
    /// maps `pe_usage_percentage()` into) agree on the same readings,
    /// including a NaN, and neither reports the busiest PE.
    #[test]
    fn furiosa_cli_average_equals_rs_average_and_skips_nan() {
        let values = [25.59, 10.0, f64::NAN, 80.0];
        let status = status_with(
            values
                .iter()
                .enumerate()
                .map(|(i, v)| pe(Some(i as u32), *v))
                .collect(),
        );
        let row = cli_row(Some(&status));
        let rs_average = mean_pe_utilization(values.iter().copied());

        let expected = (25.59 + 10.0 + 80.0) / 3.0;
        assert!((rs_average - expected).abs() < 1e-9, "{rs_average}");
        assert_eq!(row.utilization, rs_average);
        assert_ne!(
            row.utilization, 80.0,
            "the card must not read as its busiest PE"
        );
    }

    #[test]
    fn furiosa_mean_pe_utilization_is_zero_without_a_finite_reading() {
        assert_eq!(mean_pe_utilization([]), 0.0);
        assert_eq!(mean_pe_utilization([f64::NAN, f64::INFINITY]), 0.0);
        assert_eq!(mean_pe_utilization([10.0, 20.0]), 15.0);
    }

    #[test]
    fn furiosa_mean_pe_utilization_clamps_out_of_range_readings() {
        // 150 -> 100 and -5 -> 0, matching the per-PE detail keys.
        assert_eq!(mean_pe_utilization([150.0, -5.0]), 50.0);
        assert_eq!(mean_pe_utilization([150.0]), 100.0);
        assert_eq!(mean_pe_utilization([-5.0, f64::NAN]), 0.0);
    }

    /// Issue #536: an empty or missing PE list reads as an idle card with no
    /// per-PE keys.
    #[test]
    fn furiosa_empty_pe_utilizations_report_zero_utilization() {
        for row in [cli_row(Some(&status_with(Vec::new()))), cli_row(None)] {
            assert_eq!(row.utilization, 0.0);
            assert!(
                !row.detail.keys().any(|k| k.starts_with("pe_utilization_")),
                "{:?}",
                row.detail
            );
        }
    }

    /// Issue #536: the CLI path writes one two-decimal key per `pe_core`.
    #[test]
    fn furiosa_cli_writes_per_pe_detail_keys() {
        let (reader, _calls) = fake_reader_with_status(vec![Some(INFO_JSON)], STATUS_JSON_2026);
        let rows = reader.get_gpu_info();
        let detail = &rows[0].detail;
        assert_eq!(detail["pe_utilization_0"], "25.59");
        assert_eq!(detail["pe_utilization_1"], "10.00");
        assert_eq!(rows[0].utilization, (25.59 + 10.0) / 2.0);
    }

    /// Without `pe_core` (unverified Warboy layout) the list position names
    /// the PE; a malformed `pe_core` falls back the same way and does not
    /// drop the status list.
    #[test]
    fn furiosa_cli_uses_list_position_when_pe_core_is_absent_or_malformed() {
        let json = r#"[{"device":"npu0","pe_utilizations":[
            {"utilization":30.0},{"utilization":40.0},
            {"pe_core":"x","utilization":50.0},{"pe_core":-1,"utilization":60.0}]}]"#;
        let status: Vec<FuriosaSmiStatusJson> = serde_json::from_str(json).unwrap();
        assert_eq!(status[0].pe_utilizations.len(), 4);
        assert!(
            status[0]
                .pe_utilizations
                .iter()
                .all(|pe| pe.pe_core.is_none())
        );

        let row = cli_row(Some(&status[0]));
        assert_eq!(row.detail["pe_utilization_0"], "30.00");
        assert_eq!(row.detail["pe_utilization_1"], "40.00");
        assert_eq!(row.detail["pe_utilization_2"], "50.00");
        assert_eq!(row.detail["pe_utilization_3"], "60.00");
    }

    /// The shared `(core, pct)` builder the furiosa-smi-rs path feeds from
    /// `PeUtilization::core()` / `pe_usage_percentage()`: clamps, skips
    /// non-finite readings and out-of-range cores, and keeps the later of a
    /// repeated core.
    #[test]
    fn furiosa_rs_pe_builder_applies_the_shared_rules() {
        let mut detail = HashMap::new();
        insert_pe_utilization_details(
            &mut detail,
            [
                (0, 25.594),
                (1, 150.0),
                (2, -5.0),
                (3, f64::NAN),
                (4, 1.0),
                (4, 2.0),
                (MAX_PE_UTILIZATION_ENTRIES as u32, 9.0),
            ],
        );
        let mut keys: Vec<_> = detail.iter().collect();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                (&"pe_utilization_0".to_string(), &"25.59".to_string()),
                (&"pe_utilization_1".to_string(), &"100.00".to_string()),
                (&"pe_utilization_2".to_string(), &"0.00".to_string()),
                (&"pe_utilization_4".to_string(), &"2.00".to_string()),
            ]
        );
    }

    /// A core at or above the cap gets no key but still counts toward the
    /// card average.
    #[test]
    fn furiosa_out_of_range_core_counts_toward_the_average_only() {
        let status = status_with(vec![pe(Some(0), 10.0), pe(Some(500), 30.0)]);
        let row = cli_row(Some(&status));
        assert_eq!(row.utilization, 20.0);
        assert!(row.detail.contains_key("pe_utilization_0"));
        assert!(!row.detail.contains_key("pe_utilization_500"));
    }

    #[test]
    fn test_extract_first_device_name_rngd_format() {
        assert_eq!(
            extract_first_device_name("npu4:[0, 7], npu5:[0, 7]"),
            "npu4"
        );
    }

    #[test]
    fn test_extract_first_device_name_legacy_format() {
        assert_eq!(extract_first_device_name("npu0"), "npu0");
    }

    #[test]
    fn test_extract_first_device_name_single_rngd() {
        assert_eq!(extract_first_device_name("npu2:[0, 3]"), "npu2");
    }

    #[test]
    fn test_extract_process_name_full_path() {
        assert_eq!(extract_process_name("/usr/bin/python3 train.py"), "python3");
    }

    #[test]
    fn test_extract_process_name_simple() {
        assert_eq!(extract_process_name("train"), "train");
    }

    #[test]
    fn test_extract_process_name_empty() {
        assert_eq!(extract_process_name(""), "unknown");
    }
}
