//! NVIDIA GPU mock template generator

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

//! The exposition mirrors what a real NVIDIA host serves from `all-smi api`
//! with the NVML reader (`src/device/readers/nvidia.rs`):
//!
//! * the generic `all_smi_gpu_*` series from `src/api/metrics/gpu.rs`, with
//!   the host as `instance` and `all_smi_ane_utilization` at 0;
//! * `all_smi_gpu_info` with `type="GPU"` and the static detail labels
//!   `create_device_detail` writes, sorted as the exporter sorts them;
//! * the gauges the exporter derives from that detail map (PCIe link,
//!   maximum clocks, power limits);
//! * the host CPU and memory families from `src/api/metrics/cpu.rs` and
//!   `src/api/metrics/memory.rs`, shaped like the Linux CPU reader;
//! * `all_smi_gpu_mig_mode` for every MIG-capable board, since the MIG reader
//!   reports the mode even when MIG is off;
//! * the optional vGPU, MIG, process, NUMA, GSP and NvLink families, each
//!   behind its own `ALL_SMI_MOCK_*` switch.
//!
//! Series the real exporter never emits (`all_smi_gpu_pstate`,
//! `all_smi_gpu_process_count`, `all_smi_nvidia_driver_version`,
//! `all_smi_cpu_model`) are not served, and neither are the GPM gauges and the
//! NvLink `bandwidth_mb_s` label, which the reader leaves empty.

use crate::mock::constants::{DEFAULT_CUDA_VERSION, DEFAULT_NVIDIA_DRIVER_VERSION};
use crate::mock::metrics::{CpuMetrics, GpuMetrics, MemoryMetrics};
use crate::mock::templates::host_metrics::{self, HostCpuProfile, HostMemory, LINUX_INTEL_CPU};
use all_smi::traits::mock_generator::{
    MockConfig, MockData, MockGenerator, MockPlatform, MockResult,
};

/// Environment variable that gates hardware-detail metric emission in NVIDIA
/// mock responses.
///
/// When set to any non-empty value the mock will emit:
/// * NUMA node id
/// * GSP firmware mode and version
/// * NvLink remote endpoint classification per active link
/// * Thermal thresholds (slowdown, shutdown, max-operating, acoustic)
/// * Canonical P-state gauge (`all_smi_gpu_performance_state`) and the
///   matching `performance_state` label on `all_smi_gpu_info`
///
/// When unset (the default) these are left out, simulating an older driver
/// or a node where NVML does not expose these extended APIs.
pub const HARDWARE_DETAILS_ENV_VAR: &str = "ALL_SMI_MOCK_HARDWARE_DETAILS";

/// `true` when the hardware-detail mock mode is enabled via env var.
pub fn is_hardware_details_enabled() -> bool {
    std::env::var(HARDWARE_DETAILS_ENV_VAR)
        .map(|v| !v.is_empty())
        .unwrap_or(false)
}

/// x86_64 Linux host with an AMD CPU, as read by `src/device/cpu_linux.rs`.
pub const LINUX_AMD_CPU: HostCpuProfile = HostCpuProfile {
    architecture: "x86_64",
    platform_type: "Amd",
    reports_power: false,
    socket_temperature: false,
};

/// aarch64 Linux host (Grace, Jetson), as read by `src/device/cpu_linux.rs`.
/// `uname -m` reports `aarch64` there.
pub const LINUX_ARM_CPU: HostCpuProfile = HostCpuProfile {
    architecture: "aarch64",
    platform_type: "Arm",
    reports_power: false,
    socket_temperature: false,
};

/// Fixed thermal thresholds, typical of H100 / A100 datacenter boards.
/// Thresholds never change at runtime on real hardware.
const THRESHOLD_SLOWDOWN: u32 = 90;
const THRESHOLD_SHUTDOWN: u32 = 95;
const THRESHOLD_MAX_OPERATING: u32 = 87;
const THRESHOLD_ACOUSTIC: u32 = 77;

/// GSP firmware mode the mock reports (`1=enabled`).
const GSP_MODE_ENABLED: u8 = 1;

/// VBIOS version string, in the dotted form NVML returns (the spelling the
/// repository's fully detailed NVIDIA fixture uses).
const VBIOS_VERSION: &str = "96.00.89.00.01";

/// Which optional families the NVIDIA mock serves. Read from the
/// `ALL_SMI_MOCK_*` environment variables by [`NvidiaMockFeatures::from_env`];
/// tests build it directly so they do not race on the process environment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NvidiaMockFeatures {
    /// `ALL_SMI_MOCK_HARDWARE_DETAILS`: thresholds, P-state, NUMA, GSP, NvLink.
    pub hardware_details: bool,
    /// `ALL_SMI_MOCK_VGPU`: vGPU host and instance families.
    pub vgpu: bool,
    /// `ALL_SMI_MOCK_MIG`: MIG enabled with live instances.
    pub mig: bool,
    /// `ALL_SMI_MOCK_PROCESSES`: per-process rows.
    pub processes: bool,
    /// `ALL_SMI_MOCK_TOPOLOGY`: NUMA and NvLink rows only.
    pub topology: bool,
}

impl NvidiaMockFeatures {
    /// Every optional family on, as the Prometheus fixtures are captured.
    #[cfg(test)]
    pub const ALL: Self = Self {
        hardware_details: true,
        vgpu: true,
        mig: true,
        processes: true,
        topology: true,
    };

    /// The switches as the environment sets them.
    pub fn from_env() -> Self {
        Self {
            hardware_details: is_hardware_details_enabled(),
            vgpu: super::vgpu::is_vgpu_enabled(),
            mig: super::mig::is_mig_enabled(),
            processes: super::process::is_process_mock_enabled(),
            topology: super::topology::is_topology_enabled(),
        }
    }
}

/// Static board figures the NVML reader caches per device at startup
/// (`create_device_detail`), plus the NvLink count and MIG capability.
///
/// Approximate figures from `nvidia-smi -q` on each generation's SXM board;
/// they shape label values and keep the live readings plausible (power under
/// the limit, clock under the maximum).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NvidiaBoardSpec {
    /// `architecture` detail label, the `Debug` spelling of
    /// `DeviceArchitecture`.
    pub architecture: &'static str,
    /// `power_limit_current`, `power_limit_default` and `power_limit_max`.
    pub power_limit_watts: u32,
    /// `power_limit_min`.
    pub power_limit_min_watts: u32,
    /// `clock_graphics_max`, the ceiling of `all_smi_gpu_frequency_mhz`.
    pub clock_graphics_max_mhz: u32,
    /// `clock_memory_max`.
    pub clock_memory_max_mhz: u32,
    /// PCIe generation, current and maximum.
    pub pcie_gen: u32,
    /// PCIe link width, current and maximum.
    pub pcie_width: u32,
    /// Active NvLinks per GPU, every one to an NvSwitch on HGX boards.
    pub nvlinks: u32,
    /// Whether `mig_mode()` answers, so the MIG reader reports the board.
    pub mig_capable: bool,
}

/// Board figures for the GPU named `name`. Unknown names get the Hopper
/// figures without MIG.
pub fn board_spec(name: &str) -> NvidiaBoardSpec {
    const HOPPER: NvidiaBoardSpec = NvidiaBoardSpec {
        architecture: "Hopper",
        power_limit_watts: 700,
        power_limit_min_watts: 200,
        clock_graphics_max_mhz: 1980,
        clock_memory_max_mhz: 2619,
        pcie_gen: 5,
        pcie_width: 16,
        nvlinks: super::topology::LINKS_PER_GPU,
        mig_capable: true,
    };
    let has = |needles: &[&str]| needles.iter().any(|n| name.contains(n));
    if has(&["B200", "B100", "B300", "GB200", "GB300"]) {
        NvidiaBoardSpec {
            architecture: "Blackwell",
            power_limit_watts: 1000,
            clock_graphics_max_mhz: 1965,
            clock_memory_max_mhz: 3996,
            ..HOPPER
        }
    } else if has(&["H100", "H200", "H800", "GH200"]) {
        HOPPER
    } else if has(&["A100", "A800", "A30"]) {
        NvidiaBoardSpec {
            architecture: "Ampere",
            power_limit_watts: 400,
            power_limit_min_watts: 100,
            clock_graphics_max_mhz: 1410,
            clock_memory_max_mhz: 1593,
            pcie_gen: 4,
            nvlinks: 12,
            ..HOPPER
        }
    } else {
        NvidiaBoardSpec {
            mig_capable: false,
            ..HOPPER
        }
    }
}

/// NVML UUID of a mock GPU: `GPU-` and a lowercase 8-4-4-4-12 hex UUID, the
/// form `nvmlDeviceGetUUID` returns.
pub fn nvidia_uuid(rng: &mut impl rand::RngExt) -> String {
    format!(
        "GPU-{}",
        crate::mock::metrics::gpu::generate_uuid_with_rng(rng).to_lowercase()
    )
}

/// P-state the mock derives from utilization (0 fastest, 15 idlest).
fn pstate_for(utilization: f32) -> u32 {
    if utilization > 80.0 {
        0
    } else if utilization > 50.0 {
        2
    } else if utilization > 20.0 {
        5
    } else if utilization > 0.0 {
        8
    } else {
        12
    }
}

/// `Debug` spelling of nvml-wrapper's `PerformanceState`, which the reader
/// writes as the `performance_state` detail label.
fn pstate_debug_name(pstate: u32) -> &'static str {
    const NAMES: [&str; 16] = [
        "Zero", "One", "Two", "Three", "Four", "Five", "Six", "Seven", "Eight", "Nine", "Ten",
        "Eleven", "Twelve", "Thirteen", "Fourteen", "Fifteen",
    ];
    NAMES.get(pstate as usize).copied().unwrap_or("Unknown")
}

/// CPU reader profile for the host CPU model.
fn host_cpu_profile(model: &str) -> HostCpuProfile {
    let lower = model.to_lowercase();
    if lower.contains("intel") {
        LINUX_INTEL_CPU
    } else if lower.contains("amd") {
        LINUX_AMD_CPU
    } else {
        LINUX_ARM_CPU
    }
}

/// The mock CPU as the Linux CPU reader reports it: one row per logical
/// CPU, `core_count` equal to the logical CPU count (the reader counts
/// `processor` lines for both), and every socket carrying the overall
/// utilization.
pub(crate) fn linux_reader_cpu(cpu: &CpuMetrics) -> CpuMetrics {
    let mut view = cpu.clone();
    let logical = cpu.thread_count.max(cpu.core_count);
    view.core_count = logical;
    view.thread_count = logical;
    let source = &cpu.per_core_utilization;
    if !source.is_empty() {
        view.per_core_utilization = (0..logical as usize)
            .map(|k| source[k % source.len()])
            .collect();
    }
    view.socket_utilizations = vec![cpu.utilization; cpu.socket_count.max(1) as usize];
    view
}

/// NVIDIA GPU mock generator
pub struct NvidiaMockGenerator {
    gpu_name: String,
    instance_name: String,
}

impl NvidiaMockGenerator {
    pub fn new(gpu_name: Option<String>, instance_name: String) -> Self {
        Self {
            gpu_name: gpu_name.unwrap_or_else(|| "NVIDIA H100 80GB HBM3".to_string()),
            instance_name,
        }
    }

    /// Build the NVIDIA template with the optional families the environment
    /// enables.
    pub fn build_nvidia_template(
        &self,
        gpus: &[GpuMetrics],
        cpu: &CpuMetrics,
        memory: &MemoryMetrics,
    ) -> String {
        self.build_nvidia_template_with(gpus, cpu, memory, NvidiaMockFeatures::from_env())
    }

    /// Build the NVIDIA template with an explicit feature set.
    pub fn build_nvidia_template_with(
        &self,
        gpus: &[GpuMetrics],
        cpu: &CpuMetrics,
        memory: &MemoryMetrics,
        features: NvidiaMockFeatures,
    ) -> String {
        let mut template = String::with_capacity(16384);
        let spec = board_spec(&self.gpu_name);

        // GpuMetricExporter, in its family order.
        self.add_gpu_metrics(&mut template, gpus);
        self.add_gpu_info_metric(&mut template, gpus, spec, features);
        self.add_detail_gauges(&mut template, gpus, spec);
        if features.hardware_details {
            self.add_performance_state(&mut template, gpus);
            self.add_thermal_threshold_metrics(&mut template, gpus);
        }

        if features.processes {
            super::process::add_live_process_template(&mut template, gpus);
        }

        let host_cpu = linux_reader_cpu(cpu);
        host_metrics::add_cpu_metrics(
            &mut template,
            &self.instance_name,
            &host_cpu,
            host_cpu_profile(&cpu.model),
        );
        host_metrics::add_memory_metrics(
            &mut template,
            &self.instance_name,
            &HostMemory::from_metrics(memory),
        );

        super::common::add_chassis_metrics(&mut template, &self.instance_name);

        if features.vgpu {
            super::vgpu::add_vgpu_template(
                &mut template,
                &self.instance_name,
                &self.gpu_name,
                gpus,
            );
        }

        // The MIG reader reports every board whose `mig_mode()` answers,
        // enabled or not; instances exist only with MIG on.
        if features.mig {
            super::mig::add_mig_template(&mut template, &self.instance_name, &self.gpu_name, gpus);
        } else if spec.mig_capable {
            super::mig::add_mig_mode_rows(
                &mut template,
                &self.instance_name,
                &self.gpu_name,
                gpus,
                false,
            );
        }

        // HardwareMetricExporter. NUMA and NvLink come from one source
        // whichever switch asks for them, so each family appears once.
        let topology_rows = features.hardware_details || features.topology;
        if topology_rows {
            super::topology::add_numa_rows(
                &mut template,
                &self.gpu_name,
                &self.instance_name,
                gpus,
            );
        }
        if features.hardware_details {
            self.add_gsp_metrics(&mut template, gpus);
        }
        if topology_rows {
            super::topology::add_nvlink_rows(
                &mut template,
                &self.gpu_name,
                &self.instance_name,
                gpus,
                spec.nvlinks,
            );
        }

        template
    }

    /// GPU-family base labels shared by the generic series.
    fn gpu_labels(&self, i: usize, gpu: &GpuMetrics) -> String {
        format!(
            "gpu=\"{}\", instance=\"{}\", gpu_uuid=\"{}\", gpu_index=\"{i}\"",
            self.gpu_name, self.instance_name, gpu.uuid
        )
    }

    fn add_family(template: &mut String, name: &str, help: &str) {
        template.push_str(&format!("# HELP {name} {help}\n"));
        template.push_str(&format!("# TYPE {name} gauge\n"));
    }

    fn add_gpu_metrics(&self, template: &mut String, gpus: &[GpuMetrics]) {
        let gpu_metrics = [
            (
                "all_smi_gpu_utilization",
                "GPU utilization percentage (omitted when the device reports no utilization)",
                "UTIL",
            ),
            (
                "all_smi_gpu_memory_used_bytes",
                "GPU memory used in bytes",
                "MEM_USED",
            ),
            (
                "all_smi_gpu_memory_total_bytes",
                "GPU memory total in bytes",
                "MEM_TOTAL",
            ),
            (
                "all_smi_gpu_temperature_celsius",
                "GPU temperature in celsius (omitted when no sensor reports one)",
                "TEMP",
            ),
            (
                "all_smi_gpu_power_consumption_watts",
                "GPU power consumption in watts (omitted when the device reports no power)",
                "POWER",
            ),
            (
                "all_smi_gpu_frequency_mhz",
                "GPU frequency in MHz (omitted when the device exposes no clock probe)",
                "FREQ",
            ),
        ];

        for (metric_name, help_text, key) in gpu_metrics {
            Self::add_family(template, metric_name, help_text);
            for (i, gpu) in gpus.iter().enumerate() {
                let labels = self.gpu_labels(i, gpu);
                template.push_str(&format!("{metric_name}{{{labels}}} {{{{{key}_{i}}}}}\n"));
            }
        }

        // The shared exporter emits this for every non-Apple device at 0;
        // `all_smi_ane_power_watts` is Apple-only and stays out.
        Self::add_family(
            template,
            "all_smi_ane_utilization",
            "ANE utilization in mW (omitted when the native metrics source is unavailable)",
        );
        for (i, gpu) in gpus.iter().enumerate() {
            let labels = self.gpu_labels(i, gpu);
            template.push_str(&format!("all_smi_ane_utilization{{{labels}}} 0\n"));
        }
    }

    /// `all_smi_gpu_info` with `type="GPU"` and the static detail labels
    /// `create_device_detail` writes, sorted by label name as the exporter
    /// sorts them. The PCIe current link keys are volatile and travel only as
    /// their gauges.
    fn add_gpu_info_metric(
        &self,
        template: &mut String,
        gpus: &[GpuMetrics],
        spec: NvidiaBoardSpec,
        features: NvidiaMockFeatures,
    ) {
        Self::add_family(template, "all_smi_gpu_info", "GPU/NPU device information");
        for (i, gpu) in gpus.iter().enumerate() {
            let detail = device_detail(gpu, spec, features)
                .iter()
                .map(|(k, v)| format!("{k}=\"{v}\""))
                .collect::<Vec<_>>()
                .join(", ");
            template.push_str(&format!(
                "all_smi_gpu_info{{{}, type=\"GPU\", {detail}}} 1\n",
                self.gpu_labels(i, gpu)
            ));
        }
    }

    /// The gauges `export_cuda_metrics` reads out of the static detail map.
    /// Values equal the matching `all_smi_gpu_info` labels.
    fn add_detail_gauges(&self, template: &mut String, gpus: &[GpuMetrics], spec: NvidiaBoardSpec) {
        let gauges = [
            (
                "all_smi_gpu_pcie_gen_current",
                "Current PCIe generation",
                spec.pcie_gen,
            ),
            (
                "all_smi_gpu_pcie_width_current",
                "Current PCIe link width",
                spec.pcie_width,
            ),
            (
                "all_smi_gpu_clock_graphics_max_mhz",
                "Maximum graphics clock in MHz",
                spec.clock_graphics_max_mhz,
            ),
            (
                "all_smi_gpu_clock_memory_max_mhz",
                "Maximum memory clock in MHz",
                spec.clock_memory_max_mhz,
            ),
            (
                "all_smi_gpu_power_limit_current_watts",
                "Current power limit in watts",
                spec.power_limit_watts,
            ),
            (
                "all_smi_gpu_power_limit_max_watts",
                "Maximum power limit in watts",
                spec.power_limit_watts,
            ),
        ];
        for (name, help, value) in gauges {
            Self::add_family(template, name, help);
            for (i, gpu) in gpus.iter().enumerate() {
                let labels = self.gpu_labels(i, gpu);
                template.push_str(&format!("{name}{{{labels}}} {value}\n"));
            }
        }
    }

    fn add_performance_state(&self, template: &mut String, gpus: &[GpuMetrics]) {
        Self::add_family(
            template,
            "all_smi_gpu_performance_state",
            "GPU performance state (0=P0 fastest, 15=P15 idlest; metric is omitted when the device does not report a P-state)",
        );
        for (i, gpu) in gpus.iter().enumerate() {
            let labels = self.gpu_labels(i, gpu);
            template.push_str(&format!(
                "all_smi_gpu_performance_state{{{labels}}} {{{{PSTATE_{i}}}}}\n"
            ));
        }
    }

    /// Thermal thresholds. Fixed values, since thresholds never change on
    /// real hardware.
    fn add_thermal_threshold_metrics(&self, template: &mut String, gpus: &[GpuMetrics]) {
        for (metric_name, help_text, value) in [
            (
                "all_smi_gpu_temperature_threshold_slowdown_celsius",
                "GPU slowdown temperature threshold in Celsius",
                THRESHOLD_SLOWDOWN,
            ),
            (
                "all_smi_gpu_temperature_threshold_shutdown_celsius",
                "GPU shutdown temperature threshold in Celsius",
                THRESHOLD_SHUTDOWN,
            ),
            (
                "all_smi_gpu_temperature_threshold_max_operating_celsius",
                "GPU maximum operating temperature threshold in Celsius",
                THRESHOLD_MAX_OPERATING,
            ),
            (
                "all_smi_gpu_temperature_threshold_acoustic_celsius",
                "GPU acoustic (noise) temperature threshold in Celsius",
                THRESHOLD_ACOUSTIC,
            ),
        ] {
            Self::add_family(template, metric_name, help_text);
            for (i, gpu) in gpus.iter().enumerate() {
                let labels = self.gpu_labels(i, gpu);
                template.push_str(&format!("{metric_name}{{{labels}}} {value}\n"));
            }
        }
    }

    /// GSP firmware mode and version. On a GSP-enabled driver NVML reports
    /// the driver version as the GSP firmware version.
    fn add_gsp_metrics(&self, template: &mut String, gpus: &[GpuMetrics]) {
        Self::add_family(
            template,
            "all_smi_gpu_gsp_firmware_mode",
            "GSP firmware mode (0=disabled, 1=enabled, 2=default); omitted when the driver does not expose the GSP firmware API",
        );
        for (i, gpu) in gpus.iter().enumerate() {
            let labels = self.gpu_labels(i, gpu);
            template.push_str(&format!(
                "all_smi_gpu_gsp_firmware_mode{{{labels}}} {GSP_MODE_ENABLED}\n"
            ));
        }

        Self::add_family(
            template,
            "all_smi_gpu_gsp_firmware_version_info",
            "GSP firmware version, encoded as a constant 1 with the version in a `version` label; omitted when unsupported",
        );
        for (i, gpu) in gpus.iter().enumerate() {
            let labels = self.gpu_labels(i, gpu);
            template.push_str(&format!(
                "all_smi_gpu_gsp_firmware_version_info{{{labels}, version=\"{DEFAULT_NVIDIA_DRIVER_VERSION}\"}} 1\n"
            ));
        }
    }

    /// Render dynamic values for NVIDIA GPUs with the optional families the
    /// environment enables.
    pub fn render_nvidia_response(
        &self,
        template: &str,
        gpus: &[GpuMetrics],
        cpu: &CpuMetrics,
        memory: &MemoryMetrics,
    ) -> String {
        self.render_nvidia_response_with(
            template,
            gpus,
            cpu,
            memory,
            NvidiaMockFeatures::from_env(),
        )
    }

    /// Render dynamic values with an explicit feature set.
    ///
    /// The generator is built with an empty GPU name here, so the board
    /// figures are read back from the template's own `all_smi_gpu_info`
    /// labels: power stays at or under `power_limit_current` and the clock
    /// at or under `clock_graphics_max`, as NVML enforces.
    pub fn render_nvidia_response_with(
        &self,
        template: &str,
        gpus: &[GpuMetrics],
        cpu: &CpuMetrics,
        memory: &MemoryMetrics,
        features: NvidiaMockFeatures,
    ) -> String {
        let mut response = template.to_string();
        let power_cap = info_label_number(template, "power_limit_current").unwrap_or(f64::MAX);
        let clock_cap = info_label_number(template, "clock_graphics_max").unwrap_or(f64::MAX);

        for (i, gpu) in gpus.iter().enumerate() {
            let power = f64::from(gpu.power_consumption_watts).min(power_cap);
            let freq = f64::from(gpu.frequency_mhz).min(clock_cap);
            response = response
                // NVML reports utilization as a whole percentage.
                .replace(
                    &format!("{{{{UTIL_{i}}}}}"),
                    &format!("{:.0}", gpu.utilization.clamp(0.0, 100.0)),
                )
                .replace(
                    &format!("{{{{MEM_USED_{i}}}}}"),
                    &gpu.memory_used_bytes.to_string(),
                )
                .replace(
                    &format!("{{{{MEM_TOTAL_{i}}}}}"),
                    &gpu.memory_total_bytes.to_string(),
                )
                .replace(
                    &format!("{{{{TEMP_{i}}}}}"),
                    &gpu.temperature_celsius.to_string(),
                )
                .replace(&format!("{{{{POWER_{i}}}}}"), &format!("{power:.3}"))
                .replace(&format!("{{{{FREQ_{i}}}}}"), &format!("{freq:.0}"))
                .replace(
                    &format!("{{{{PSTATE_{i}}}}}"),
                    &pstate_for(gpu.utilization).to_string(),
                );
        }

        response = host_metrics::render_cpu_metrics(response, &linux_reader_cpu(cpu), 0.0);
        response = host_metrics::render_memory_metrics(response, &HostMemory::from_metrics(memory));
        response = super::common::render_chassis_metrics(response, gpus);

        if features.processes {
            response = super::process::render_process_response(response, gpus);
        }
        if features.vgpu {
            response = super::vgpu::render_vgpu_response(response, gpus);
        }
        if features.mig {
            response = super::mig::render_mig_response(response, gpus);
        }

        response
    }
}

/// The value of the first `all_smi_gpu_info` label named `key`, as a number.
fn info_label_number(template: &str, key: &str) -> Option<f64> {
    let line = template
        .lines()
        .find(|l| l.starts_with("all_smi_gpu_info{"))?;
    let needle = format!(", {key}=\"");
    let start = line.find(&needle)? + needle.len();
    let rest = &line[start..];
    rest[..rest.find('"')?].parse().ok()
}

/// The static detail labels `create_device_detail` writes for a discrete
/// datacenter board, in label-name order. Values use the reader's own
/// spellings: the `Debug` form of each nvml-wrapper enum, `{:.2}` watts, and
/// `"1"`/`"0"` for the MIG mode (`format!("{:?}", u32)`).
fn device_detail(
    gpu: &GpuMetrics,
    spec: NvidiaBoardSpec,
    features: NvidiaMockFeatures,
) -> Vec<(&'static str, String)> {
    let watts = |w: u32| format!("{w}.00");
    let mut detail = vec![
        ("architecture", spec.architecture.to_string()),
        ("brand", "Nvidia".to_string()),
        (
            "clock_graphics_max",
            spec.clock_graphics_max_mhz.to_string(),
        ),
        ("clock_memory_max", spec.clock_memory_max_mhz.to_string()),
        ("compute_mode", "Default".to_string()),
        ("cuda_version", DEFAULT_CUDA_VERSION.to_string()),
        ("driver_version", DEFAULT_NVIDIA_DRIVER_VERSION.to_string()),
        ("ecc_mode_current", "Enabled".to_string()),
        ("lib_name", "CUDA".to_string()),
        ("lib_version", DEFAULT_CUDA_VERSION.to_string()),
        ("pcie_gen_max", spec.pcie_gen.to_string()),
        ("pcie_width_max", spec.pcie_width.to_string()),
        ("power_limit_current", watts(spec.power_limit_watts)),
        ("power_limit_default", watts(spec.power_limit_watts)),
        ("power_limit_max", watts(spec.power_limit_watts)),
        ("power_limit_min", watts(spec.power_limit_min_watts)),
        ("vbios_version", VBIOS_VERSION.to_string()),
    ];
    if spec.mig_capable {
        let mode = if features.mig { "1" } else { "0" };
        detail.push(("mig_mode_current", mode.to_string()));
    }
    // The reader caches the startup P-state; the mock shows it under the
    // same switch as the live P-state gauge.
    if features.hardware_details {
        detail.push((
            "performance_state",
            pstate_debug_name(pstate_for(gpu.utilization)).to_string(),
        ));
    }
    detail.sort();
    detail
}

impl MockGenerator for NvidiaMockGenerator {
    fn generate(&self, config: &MockConfig) -> MockResult<MockData> {
        self.validate_config(config)?;

        use crate::mock::metrics::PlatformType;
        let gpus: Vec<GpuMetrics> =
            crate::mock::generator::generate_gpus(&self.gpu_name, &PlatformType::Nvidia)
                .into_iter()
                .take(config.device_count)
                .collect();
        let cpu = crate::mock::generator::generate_cpu_metrics(&PlatformType::Nvidia);
        let memory = crate::mock::generator::generate_memory_metrics();

        let template = self.build_nvidia_template(&gpus, &cpu, &memory);
        let response = self.render_nvidia_response(&template, &gpus, &cpu, &memory);

        Ok(MockData {
            response,
            content_type: "text/plain; version=0.0.4".to_string(),
            timestamp: chrono::Utc::now(),
            platform: MockPlatform::Nvidia,
        })
    }

    fn generate_template(&self, config: &MockConfig) -> MockResult<String> {
        self.validate_config(config)?;

        use crate::mock::metrics::PlatformType;
        let gpus = super::common::generate_empty_gpu_metrics(config.device_count, 85_899_345_920);
        let cpu = crate::mock::generator::generate_cpu_metrics(&PlatformType::Nvidia);
        let memory = MemoryMetrics {
            total_bytes: 1_099_511_627_776,
            used_bytes: 0,
            available_bytes: 1_099_511_627_776,
            free_bytes: 1_099_511_627_776,
            cached_bytes: 0,
            buffers_bytes: 0,
            swap_total_bytes: 0,
            swap_used_bytes: 0,
            swap_free_bytes: 0,
            utilization: 0.0,
        };

        Ok(self.build_nvidia_template(&gpus, &cpu, &memory))
    }

    fn render(&self, template: &str, config: &MockConfig) -> MockResult<String> {
        self.validate_config(config)?;

        // This would use actual dynamic values in production
        Ok(template.to_string())
    }

    fn platform(&self) -> MockPlatform {
        MockPlatform::Nvidia
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_gpu(i: usize) -> GpuMetrics {
        GpuMetrics {
            uuid: format!("GPU-{i}"),
            utilization: 50.0,
            memory_used_bytes: 1024,
            memory_total_bytes: 80 * (1 << 30),
            temperature_celsius: 65,
            power_consumption_watts: 900.0,
            frequency_mhz: 2100,
            ane_utilization_watts: 0.0,
            thermal_pressure_level: None,
        }
    }

    fn make_gpus(count: usize) -> Vec<GpuMetrics> {
        (0..count).map(make_gpu).collect()
    }

    fn make_cpu_metrics() -> CpuMetrics {
        CpuMetrics {
            model: "Intel(R) Xeon(R) Gold 6248R CPU @ 3.00GHz".to_string(),
            utilization: 10.0,
            socket_count: 2,
            core_count: 4,
            thread_count: 8,
            frequency_mhz: 2400,
            temperature_celsius: Some(50),
            power_consumption_watts: Some(100.0),
            socket_utilizations: vec![12.0, 8.0],
            p_core_count: None,
            e_core_count: None,
            gpu_core_count: None,
            p_core_utilization: None,
            e_core_utilization: None,
            p_cluster_frequency_mhz: None,
            e_cluster_frequency_mhz: None,
            per_core_utilization: vec![10.0, 20.0, 30.0, 40.0],
        }
    }

    fn make_memory_metrics() -> MemoryMetrics {
        MemoryMetrics {
            total_bytes: 1024,
            used_bytes: 512,
            available_bytes: 512,
            free_bytes: 256,
            cached_bytes: 0,
            buffers_bytes: 0,
            swap_total_bytes: 0,
            swap_used_bytes: 0,
            swap_free_bytes: 0,
            utilization: 50.0,
        }
    }

    /// Memory fixture with a configured swap area, used by the
    /// issue #220 swap-emission tests.
    fn make_memory_metrics_with_swap() -> MemoryMetrics {
        MemoryMetrics {
            swap_total_bytes: 4_294_967_296,
            swap_used_bytes: 536_870_912,
            swap_free_bytes: 3_758_096_384,
            ..make_memory_metrics()
        }
    }

    fn generator() -> NvidiaMockGenerator {
        NvidiaMockGenerator::new(
            Some("NVIDIA H100 80GB HBM3".to_string()),
            "node-0001".to_string(),
        )
    }

    fn template_with(features: NvidiaMockFeatures, gpus: &[GpuMetrics]) -> String {
        generator().build_nvidia_template_with(
            gpus,
            &make_cpu_metrics(),
            &make_memory_metrics(),
            features,
        )
    }

    fn rendered_with(features: NvidiaMockFeatures, gpus: &[GpuMetrics]) -> String {
        let tpl = template_with(features, gpus);
        generator().render_nvidia_response_with(
            &tpl,
            gpus,
            &make_cpu_metrics(),
            &make_memory_metrics(),
            features,
        )
    }

    fn sample(out: &str, prefix: &str) -> f64 {
        out.lines()
            .find(|l| l.starts_with(prefix))
            .and_then(|l| l.rsplit(' ').next())
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| panic!("no sample for {prefix} in:\n{out}"))
    }

    fn help_count(out: &str, family: &str) -> usize {
        out.matches(&format!("# HELP {family} ")).count()
    }

    /// The series the real exporter emits for an NVIDIA host are all there,
    /// once each, and the mock-only series are gone.
    #[test]
    fn nvidia_mock_emits_the_real_exporter_series() {
        let out = rendered_with(NvidiaMockFeatures::ALL, &make_gpus(2));
        assert!(!out.contains("{{"), "unfilled placeholder:\n{out}");
        for name in [
            "all_smi_gpu_utilization{",
            "all_smi_gpu_memory_used_bytes{",
            "all_smi_gpu_memory_total_bytes{",
            "all_smi_gpu_temperature_celsius{",
            "all_smi_gpu_power_consumption_watts{",
            "all_smi_gpu_frequency_mhz{",
            "all_smi_ane_utilization{",
            "all_smi_gpu_info{",
            "all_smi_gpu_pcie_gen_current{",
            "all_smi_gpu_pcie_width_current{",
            "all_smi_gpu_clock_graphics_max_mhz{",
            "all_smi_gpu_clock_memory_max_mhz{",
            "all_smi_gpu_power_limit_current_watts{",
            "all_smi_gpu_power_limit_max_watts{",
            "all_smi_gpu_performance_state{",
            "all_smi_gpu_temperature_threshold_slowdown_celsius{",
            "all_smi_process_memory_used_bytes{",
            "all_smi_cpu_info{",
            "all_smi_cpu_utilization{",
            "all_smi_cpu_core_utilization{",
            "all_smi_memory_available_bytes{",
            "all_smi_vgpu_host_mode{",
            "all_smi_gpu_mig_mode{",
            "all_smi_mig_instance_memory_total_bytes{",
            "all_smi_gpu_numa_node_id{",
            "all_smi_gpu_gsp_firmware_mode{",
            "all_smi_gpu_gsp_firmware_version_info{",
            "all_smi_nvlink_remote_device_type{",
        ] {
            assert!(out.contains(name), "missing {name}");
        }
        for name in [
            "all_smi_gpu_pstate",
            "all_smi_gpu_process_count",
            "all_smi_nvidia_driver_version",
            "all_smi_cpu_model",
            "all_smi_cpu_cores{",
            "all_smi_gpu_sm_occupancy",
            "all_smi_gpu_memory_bandwidth_utilization",
            "bandwidth_mb_s=",
            "all_smi_ane_power_watts",
        ] {
            assert!(!out.contains(name), "unexpected {name}");
        }
        // Each family has one HELP line, even with both the hardware-detail
        // and the topology switch asking for NUMA and NvLink rows.
        let mut seen = std::collections::HashSet::new();
        for line in out.lines().filter(|l| l.starts_with("# HELP ")) {
            let family = line.split(' ').nth(2).unwrap();
            assert!(seen.insert(family), "second HELP for {family}");
        }
        assert_eq!(help_count(&out, "all_smi_gpu_numa_node_id"), 1);
        assert!(out.contains("instance=\"node-0001\", gpu_uuid=\"GPU-0\""));
    }

    /// `all_smi_gpu_info` carries `type="GPU"` and the reader's static
    /// detail labels in sorted order, with no volatile key.
    #[test]
    fn gpu_info_carries_the_sorted_static_detail_labels() {
        let out = template_with(NvidiaMockFeatures::ALL, &make_gpus(1));
        let info = out
            .lines()
            .find(|l| l.starts_with("all_smi_gpu_info{"))
            .unwrap();
        assert!(info.starts_with(
            "all_smi_gpu_info{gpu=\"NVIDIA H100 80GB HBM3\", instance=\"node-0001\", gpu_uuid=\"GPU-0\", gpu_index=\"0\", type=\"GPU\", architecture=\"Hopper\""
        ));
        let keys: Vec<&str> = info
            .split(", type=\"GPU\", ")
            .nth(1)
            .unwrap()
            .split(", ")
            .map(|kv| kv.split('=').next().unwrap())
            .collect();
        let mut sorted = keys.clone();
        sorted.sort_unstable();
        assert_eq!(keys, sorted);
        for key in [
            "driver_version",
            "cuda_version",
            "lib_name",
            "lib_version",
            "vbios_version",
            "mig_mode_current",
            "performance_state",
        ] {
            assert!(keys.contains(&key), "missing {key} in {info}");
        }
        for volatile in ["pcie_gen_current", "pcie_width_current"] {
            assert!(!keys.contains(&volatile), "volatile {volatile} in {info}");
        }
        assert!(info.contains("performance_state=\"Five\""), "{info}");
    }

    /// Label and gauge views of the same reading agree, and the live
    /// readings respect the limits the labels publish.
    #[test]
    fn detail_gauges_match_labels_and_cap_live_readings() {
        let out = rendered_with(NvidiaMockFeatures::default(), &make_gpus(1));
        let info = out
            .lines()
            .find(|l| l.starts_with("all_smi_gpu_info{"))
            .unwrap();
        assert!(info.contains("power_limit_current=\"700.00\""));
        assert!(info.contains("clock_graphics_max=\"1980\""));
        assert!(info.contains("mig_mode_current=\"0\""));
        assert!(!info.contains("performance_state"));
        assert_eq!(
            sample(&out, "all_smi_gpu_power_limit_current_watts{"),
            700.0
        );
        assert_eq!(sample(&out, "all_smi_gpu_clock_graphics_max_mhz{"), 1980.0);
        assert!(sample(&out, "all_smi_gpu_power_consumption_watts{") <= 700.0);
        assert!(sample(&out, "all_smi_gpu_frequency_mhz{") <= 1980.0);
        assert!(sample(&out, "all_smi_gpu_temperature_celsius{") < f64::from(THRESHOLD_SLOWDOWN));
        // NVML utilization is a whole percentage.
        assert!(out.contains("gpu_index=\"0\"} 50\n"), "{out}");
    }

    /// MIG mode: the label and the gauge agree in both states, and a
    /// MIG-capable board reports mode 0 with MIG off.
    #[test]
    fn mig_mode_label_and_gauge_agree() {
        for (mig, mode) in [(false, "0"), (true, "1")] {
            let features = NvidiaMockFeatures {
                mig,
                ..NvidiaMockFeatures::default()
            };
            let out = rendered_with(features, &make_gpus(2));
            assert!(out.contains(&format!("mig_mode_current=\"{mode}\"")));
            let rows: Vec<&str> = out
                .lines()
                .filter(|l| l.starts_with("all_smi_gpu_mig_mode{"))
                .collect();
            assert_eq!(rows.len(), 2);
            assert!(rows.iter().all(|l| l.ends_with(&format!(" {mode}"))));
            assert_eq!(out.contains("all_smi_mig_instance_"), mig);
        }
    }

    #[test]
    fn mock_template_omits_hardware_details_by_default() {
        let tpl = template_with(NvidiaMockFeatures::default(), &make_gpus(1));
        for metric in &[
            "all_smi_gpu_temperature_threshold_slowdown_celsius",
            "all_smi_gpu_temperature_threshold_shutdown_celsius",
            "all_smi_gpu_temperature_threshold_max_operating_celsius",
            "all_smi_gpu_temperature_threshold_acoustic_celsius",
            "all_smi_gpu_performance_state{",
            "all_smi_gpu_numa_node_id{",
            "all_smi_gpu_gsp_firmware_mode{",
            "all_smi_gpu_gsp_firmware_version_info{",
            "all_smi_nvlink_remote_device_type{",
            "all_smi_vgpu_",
            "all_smi_process_",
        ] {
            assert!(
                !tpl.contains(metric),
                "metric {metric:?} should be absent without the optional switches:\n{tpl}"
            );
        }
        assert!(tpl.contains("all_smi_gpu_utilization{"));
    }

    #[test]
    fn hardware_details_emit_numa_gsp_and_nvlink_once() {
        let features = NvidiaMockFeatures {
            hardware_details: true,
            ..NvidiaMockFeatures::default()
        };
        let tpl = template_with(features, &make_gpus(4));
        for family in [
            "all_smi_gpu_numa_node_id",
            "all_smi_gpu_gsp_firmware_mode",
            "all_smi_gpu_gsp_firmware_version_info",
            "all_smi_nvlink_remote_device_type",
        ] {
            assert_eq!(help_count(&tpl, family), 1, "{family}");
        }
        // GSP firmware version is the driver version.
        assert!(tpl.contains(&format!("version=\"{DEFAULT_NVIDIA_DRIVER_VERSION}\"")));
        // GPUs 0-1 on NUMA 0, 2-3 on NUMA 1.
        let numa: Vec<&str> = tpl
            .lines()
            .filter(|l| l.starts_with("all_smi_gpu_numa_node_id{"))
            .collect();
        assert_eq!(numa.len(), 4);
        assert!(numa[0].ends_with(" 0") && numa[1].ends_with(" 0"));
        assert!(numa[2].ends_with(" 1") && numa[3].ends_with(" 1"));
        // 18 NvLinks per Hopper GPU, every one to an NvSwitch.
        let links: Vec<&str> = tpl
            .lines()
            .filter(|l| l.starts_with("all_smi_nvlink_remote_device_type{"))
            .collect();
        assert_eq!(links.len(), 4 * 18);
        assert!(links.iter().all(|l| l.contains("remote_type=\"switch\"")));
    }

    #[test]
    fn host_cpu_follows_the_linux_reader() {
        let out = rendered_with(NvidiaMockFeatures::default(), &make_gpus(1));
        assert!(out.contains("architecture=\"x86_64\", platform_type=\"Intel\""));
        // core_count counts logical CPUs, one per-core row each.
        assert_eq!(sample(&out, "all_smi_cpu_core_count{"), 8.0);
        assert_eq!(
            out.lines()
                .filter(|l| l.starts_with("all_smi_cpu_core_utilization{"))
                .count(),
            8
        );
        // Every socket carries the overall utilization.
        let sockets: Vec<f64> = out
            .lines()
            .filter(|l| l.starts_with("all_smi_cpu_socket_utilization{"))
            .map(|l| l.rsplit(' ').next().unwrap().parse().unwrap())
            .collect();
        assert_eq!(sockets, vec![10.0, 10.0]);
        assert!(!out.contains("all_smi_cpu_power_consumption_watts"));
    }

    #[test]
    fn nvidia_uuid_has_the_nvml_shape() {
        let uuid = nvidia_uuid(&mut rand::rng());
        assert!(uuid.starts_with("GPU-"), "{uuid}");
        let body = &uuid[4..];
        let groups: Vec<usize> = body.split('-').map(str::len).collect();
        assert_eq!(groups, vec![8, 4, 4, 4, 12], "{uuid}");
        assert!(
            body.chars()
                .all(|c| c == '-' || c.is_ascii_digit() || c.is_ascii_lowercase())
        );
    }

    #[test]
    fn board_spec_follows_the_name() {
        assert_eq!(
            board_spec("NVIDIA B200 192GB HBM3").architecture,
            "Blackwell"
        );
        assert_eq!(board_spec("NVIDIA H100 80GB HBM3").architecture, "Hopper");
        assert_eq!(board_spec("NVIDIA A100-SXM4-80GB").nvlinks, 12);
        assert!(!board_spec("NVIDIA GeForce RTX 4090").mig_capable);
    }

    // --- swap metrics (issue #220) ---

    #[test]
    fn mock_template_omits_swap_metrics_when_swap_total_is_zero() {
        let tpl = template_with(NvidiaMockFeatures::default(), &make_gpus(1));
        for metric in &[
            "all_smi_swap_total_bytes",
            "all_smi_swap_used_bytes",
            "all_smi_swap_free_bytes",
        ] {
            assert!(!tpl.contains(metric), "{metric:?} present without swap");
        }
    }

    #[test]
    fn mock_render_resolves_swap_placeholders() {
        let gen_ = generator();
        let gpus = make_gpus(1);
        let memory = make_memory_metrics_with_swap();
        let features = NvidiaMockFeatures::default();
        let tpl = gen_.build_nvidia_template_with(&gpus, &make_cpu_metrics(), &memory, features);
        for metric in &[
            "all_smi_swap_total_bytes",
            "all_smi_swap_used_bytes",
            "all_smi_swap_free_bytes",
        ] {
            assert!(tpl.contains(metric), "{metric:?} absent with swap");
        }
        let rendered =
            gen_.render_nvidia_response_with(&tpl, &gpus, &make_cpu_metrics(), &memory, features);
        assert!(!rendered.contains("{{"), "{rendered}");
        assert!(rendered.contains(&memory.swap_used_bytes.to_string()));
        assert!(rendered.contains(&memory.swap_free_bytes.to_string()));
    }

    // --- env switch ---

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn is_hardware_details_enabled_reflects_env_var() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let prior = std::env::var(HARDWARE_DETAILS_ENV_VAR).ok();
        // SAFETY: `_lock` serialises every env mutation in this module, and
        // no other module reads this variable.
        unsafe { std::env::remove_var(HARDWARE_DETAILS_ENV_VAR) };
        assert!(!is_hardware_details_enabled());
        // SAFETY: see above.
        unsafe { std::env::set_var(HARDWARE_DETAILS_ENV_VAR, "1") };
        assert!(is_hardware_details_enabled());
        // SAFETY: see above.
        unsafe { std::env::set_var(HARDWARE_DETAILS_ENV_VAR, "") };
        assert!(!is_hardware_details_enabled());
        // SAFETY: see above.
        unsafe {
            match prior {
                Some(v) => std::env::set_var(HARDWARE_DETAILS_ENV_VAR, v),
                None => std::env::remove_var(HARDWARE_DETAILS_ENV_VAR),
            }
        }
    }
}
