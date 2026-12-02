//! AMD GPU mock template generator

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

use crate::mock::constants::{
    AMD_MI300X_POWER_CAP_WATTS, AMD_MI300X_VRAM_BYTES, DEFAULT_AMD_DRIVER_VERSION,
    DEFAULT_AMD_ROCM_VERSION,
};
use crate::mock::metrics::{CpuMetrics, GpuMetrics, MemoryMetrics};
use all_smi::traits::mock_generator::{
    MockConfig, MockData, MockGenerator, MockPlatform, MockResult,
};
use rand::{RngExt, rng};

// Fan speed constants (RPM)
const FAN_SPEED_HIGH_TEMP: u32 = 70; // Temperature threshold for high fan speed
const FAN_SPEED_MID_TEMP: u32 = 50; // Temperature threshold for medium fan speed
const FAN_RPM_HIGH_MIN: u32 = 2000; // Min RPM for high temperature
const FAN_RPM_HIGH_MAX: u32 = 3000; // Max RPM for high temperature
const FAN_RPM_MID_MIN: u32 = 1200; // Min RPM for medium temperature
const FAN_RPM_MID_MAX: u32 = 2000; // Max RPM for medium temperature
const FAN_RPM_LOW_MIN: u32 = 800; // Min RPM for low temperature
const FAN_RPM_LOW_MAX: u32 = 1200; // Max RPM for low temperature

// The plugin writes the link, DPM-link, power-cap, VBIOS and memory-clock
// keys whenever the matching sensor answers (API.md lists all of them for a
// Linux AMD host). The repository has no MI300X capture of their values, so
// the ones below are representative, not measured.

/// PCIe link generation and width, reported as current and as every maximum.
const PCIE_GEN: u32 = 5;
const PCIE_WIDTH: u32 = 16;
/// Lowest DPM link step, written as `Min DPM Link`.
const PCIE_MIN_DPM_LINK: &str = "Gen1 x16";
/// The `clock_memory_current` reading, in MHz.
const MEMORY_CLOCK_MHZ: u32 = 1300;
/// Lower bound of the hwmon power cap, written as `Power Cap (Min)`.
const POWER_CAP_MIN: &str = "0 W";
/// Static identity values the plugin reads from libdrm. The PCI IDs and
/// ASIC name follow libdrm's tables (`amdgpu.ids` lists `0x74A1 rev 0x00`
/// as "AMD Instinct MI300X"; libdrm names the ASIC `GFX940/MI300`); the
/// VBIOS strings are placeholders in the shape libdrm reports.
const DEVICE_ID: &str = "0x74a1";
const REVISION_ID: &str = "0x00";
const ASIC_NAME: &str = "GFX940/MI300";
const VBIOS_VERSION: &str = "113-M3000100-104";
const VBIOS_DATE: &str = "2024/02/16 09:57";

/// Idle socket power an MI300X reports (about 140 W to 148 W, #447) and the
/// board cap it reaches at full load (about 750 W, #469).
const IDLE_POWER_WATTS: f32 = 140.0;
/// Junction temperature at full load (56 C at 100% utilization, #469) and
/// an idle figure below it (38 C, the junction value the plugin's own
/// temperature tests use).
const IDLE_TEMP_CELSIUS: f32 = 38.0;
const FULL_LOAD_TEMP_CELSIUS: f32 = 56.0;

/// Calculate fan RPM based on temperature thresholds
fn calculate_fan_rpm<R: rand::RngExt>(temperature: u32, rng: &mut R) -> u32 {
    if temperature > FAN_SPEED_HIGH_TEMP {
        rng.random_range(FAN_RPM_HIGH_MIN..FAN_RPM_HIGH_MAX)
    } else if temperature > FAN_SPEED_MID_TEMP {
        rng.random_range(FAN_RPM_MID_MIN..FAN_RPM_MID_MAX)
    } else {
        rng.random_range(FAN_RPM_LOW_MIN..FAN_RPM_LOW_MAX)
    }
}

/// Usable VRAM for an AMD device name.
///
/// A `--gpu-name` that carries a size (`"AMD Radeon RX 7900 XTX 24GB"`)
/// keeps it; the default MI300X name carries none, so it resolves to the
/// usable heap an MI300X reports rather than the 192 GB marketing figure.
pub fn amd_memory_total_bytes(gpu_name: &str) -> u64 {
    if !gpu_name.contains("GB") && gpu_name.contains("MI300X") {
        return AMD_MI300X_VRAM_BYTES;
    }
    crate::mock::generator::extract_gpu_memory_gb(gpu_name) * 1024 * 1024 * 1024
}

/// PCI bus address of the mock device at `index`, in libdrm's
/// `domain:bus:dev.func` form.
fn pci_bus(index: usize) -> String {
    format!("0000:{:02x}:00.0", (0x0c + index) % 0x100)
}

/// Device UUID the Linux AMD plugin reports: AMD devices have no UUID, so
/// the reader uses `GPU-` plus the PCI bus address.
pub fn amd_uuid(index: usize) -> String {
    format!("GPU-{}", pci_bus(index))
}

/// Socket power for the given utilization, from the MI300X idle draw up to
/// its 750 W cap.
pub fn amd_power_watts<R: rand::RngExt>(utilization: f32, rng: &mut R) -> f32 {
    let cap = AMD_MI300X_POWER_CAP_WATTS as f32;
    let span = cap - IDLE_POWER_WATTS;
    (IDLE_POWER_WATTS + rng.random_range(0.0..10.0) + utilization * 0.01 * span).clamp(100.0, cap)
}

/// Junction temperature for the given utilization. MI300-series boards have
/// no edge sensor, so the reader reports junction.
pub fn amd_temperature_celsius<R: rand::RngExt>(utilization: f32, rng: &mut R) -> u32 {
    let span = FULL_LOAD_TEMP_CELSIUS - IDLE_TEMP_CELSIUS;
    (IDLE_TEMP_CELSIUS + rng.random_range(0.0..3.0) + utilization * 0.01 * span).clamp(30.0, 95.0)
        as u32
}

/// Whether a device of this name reports a tachometer. The plugin fills
/// `fan_speed_rpm` only when hwmon has `fan1_input`, and the exporter omits
/// the fan family otherwise. The mock assumes passively cooled Instinct
/// boards have none (the repository has no MI300X fan reading either way)
/// and that a Radeon card has one.
fn has_fan(gpu_name: &str) -> bool {
    !gpu_name.contains("Instinct")
}

/// AMD GPU mock generator.
///
/// The exposition mirrors what a Linux host running the AMD companion
/// plugin serves from `src/api/metrics/gpu.rs`: the generic `all_smi_gpu_*`
/// series with the host as `instance` and `GPU-<pci bus>` as `gpu_uuid`,
/// `all_smi_ane_utilization` at 0, `all_smi_gpu_info` carrying the plugin's
/// static detail labels, the live PCIe link and memory clock gauges, and the
/// fan gauge only for cards that have a fan.
pub struct AmdGpuMockGenerator {
    gpu_name: String,
    instance_name: String,
}

impl AmdGpuMockGenerator {
    /// Create a new AMD GPU mock generator
    ///
    /// The default is the MI300X (`DEFAULT_AMD_GPU_NAME`). Other names can
    /// be passed via `--gpu-name`; a size in the name sets the memory
    /// total, for example:
    /// - "AMD Instinct MI325X 256GB"
    /// - "AMD Radeon RX 7900 XTX 24GB"
    pub fn new(gpu_name: Option<String>, instance_name: String) -> Self {
        Self {
            gpu_name: gpu_name
                .unwrap_or_else(|| crate::mock::constants::DEFAULT_AMD_GPU_NAME.to_string()),
            instance_name,
        }
    }

    /// Build AMD-specific template
    pub fn build_amd_template(
        &self,
        gpus: &[GpuMetrics],
        cpu: &CpuMetrics,
        memory: &MemoryMetrics,
    ) -> String {
        let mut template = String::with_capacity(8192);

        self.add_gpu_metrics(&mut template, gpus);
        self.add_gpu_info_metric(&mut template, gpus);
        self.add_link_and_clock_metrics(&mut template, gpus);
        if has_fan(&self.gpu_name) {
            self.add_fan_metrics(&mut template, gpus);
        }

        // The plugin reads per-process VRAM from fdinfo, so a real host
        // serves process rows when `--processes` is on.
        crate::mock::templates::process::maybe_add_process_template(
            &mut template,
            &self.instance_name,
            gpus,
        );

        self.add_system_metrics(&mut template, cpu, memory);

        template
    }

    /// GPU-family base labels shared by every per-device series.
    fn gpu_labels(&self, i: usize, gpu: &GpuMetrics) -> String {
        format!(
            "gpu=\"{}\", instance=\"{}\", gpu_uuid=\"{}\", gpu_index=\"{i}\"",
            self.gpu_name, self.instance_name, gpu.uuid
        )
    }

    fn add_family(
        &self,
        template: &mut String,
        gpus: &[GpuMetrics],
        name: &str,
        help: &str,
        value: impl Fn(usize) -> String,
    ) {
        template.push_str(&format!("# HELP {name} {help}\n"));
        template.push_str(&format!("# TYPE {name} gauge\n"));
        for (i, gpu) in gpus.iter().enumerate() {
            let labels = self.gpu_labels(i, gpu);
            template.push_str(&format!("{name}{{{labels}}} {}\n", value(i)));
        }
    }

    fn add_gpu_metrics(&self, template: &mut String, gpus: &[GpuMetrics]) {
        let families: [(&str, &str, &str); 6] = [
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
        for (name, help, key) in families {
            self.add_family(template, gpus, name, help, |i| format!("{{{{{key}_{i}}}}}"));
        }

        // The shared exporter emits this for every non-Apple device at 0;
        // `all_smi_ane_power_watts` is Apple-only and stays out.
        self.add_family(
            template,
            gpus,
            "all_smi_ane_utilization",
            "ANE utilization in mW (omitted when the native metrics source is unavailable)",
            |_| "0".to_string(),
        );
    }

    /// `all_smi_gpu_info` with `type="GPU"` and the static detail keys the
    /// Linux AMD plugin writes, sanitized and sorted as the exporter does.
    /// The plugin's per-poll keys (link, fan, memory clock) are volatile and
    /// never appear here.
    fn add_gpu_info_metric(&self, template: &mut String, gpus: &[GpuMetrics]) {
        template.push_str("# HELP all_smi_gpu_info GPU/NPU device information\n");
        template.push_str("# TYPE all_smi_gpu_info gauge\n");

        for (i, gpu) in gpus.iter().enumerate() {
            let base = self.gpu_labels(i, gpu);
            let detail = self
                .device_detail(gpu)
                .iter()
                .map(|(k, v)| format!("{k}=\"{v}\""))
                .collect::<Vec<_>>()
                .join(", ");
            template.push_str(&format!(
                "all_smi_gpu_info{{{base}, type=\"GPU\", {detail}}} 1\n"
            ));
        }
    }

    /// The static detail keys the plugin writes for a discrete GPU, under
    /// their sanitized label names, in label-name order.
    fn device_detail(&self, gpu: &GpuMetrics) -> Vec<(&'static str, String)> {
        let pci = gpu.uuid.strip_prefix("GPU-").unwrap_or(&gpu.uuid);
        let max_link = format!("Gen{PCIE_GEN} x{PCIE_WIDTH}");
        let cap = format!("{AMD_MI300X_POWER_CAP_WATTS} W");
        let mut detail = vec![
            ("asic_name", ASIC_NAME.to_string()),
            ("device_id", DEVICE_ID.to_string()),
            ("device_name", self.gpu_name.clone()),
            ("driver_version", DEFAULT_AMD_DRIVER_VERSION.to_string()),
            ("lib_name", "ROCm".to_string()),
            ("lib_version", DEFAULT_AMD_ROCM_VERSION.to_string()),
            ("max_dpm_link", max_link.clone()),
            ("max_gpu_link", max_link.clone()),
            ("max_system_link", max_link),
            ("min_dpm_link", PCIE_MIN_DPM_LINK.to_string()),
            ("pci_bus", pci.to_string()),
            ("power_cap", cap.clone()),
            ("power_cap__max_", cap),
            ("power_cap__min_", POWER_CAP_MIN.to_string()),
            ("revision_id", REVISION_ID.to_string()),
            ("rocm_version", DEFAULT_AMD_ROCM_VERSION.to_string()),
            ("vbios_date", VBIOS_DATE.to_string()),
            ("vbios_version", VBIOS_VERSION.to_string()),
        ];
        detail.sort();
        detail
    }

    /// The plugin's per-poll link and memory-clock readings, which travel
    /// as their own gauges rather than as `all_smi_gpu_info` labels.
    fn add_link_and_clock_metrics(&self, template: &mut String, gpus: &[GpuMetrics]) {
        self.add_family(
            template,
            gpus,
            "all_smi_gpu_pcie_gen_current",
            "Current PCIe generation",
            |_| PCIE_GEN.to_string(),
        );
        self.add_family(
            template,
            gpus,
            "all_smi_gpu_pcie_width_current",
            "Current PCIe link width",
            |_| PCIE_WIDTH.to_string(),
        );
        self.add_family(
            template,
            gpus,
            "all_smi_gpu_clock_memory_current_mhz",
            "Current memory clock in MHz",
            |_| MEMORY_CLOCK_MHZ.to_string(),
        );
    }

    fn add_fan_metrics(&self, template: &mut String, gpus: &[GpuMetrics]) {
        self.add_family(
            template,
            gpus,
            "all_smi_gpu_fan_speed_rpm",
            "GPU fan speed in revolutions per minute (metric is omitted when the device reports no tachometer)",
            |i| format!("{{{{FAN_{i}}}}}"),
        );
    }

    fn add_system_metrics(&self, template: &mut String, cpu: &CpuMetrics, memory: &MemoryMetrics) {
        // CPU metrics
        template.push_str("# HELP all_smi_cpu_utilization CPU utilization percentage\n");
        template.push_str("# TYPE all_smi_cpu_utilization gauge\n");
        template.push_str(&format!(
            "all_smi_cpu_utilization{{instance=\"{}\"}} {{{{CPU_UTIL}}}}\n",
            self.instance_name
        ));

        template.push_str("# HELP all_smi_cpu_core_count Total number of CPU cores\n");
        template.push_str("# TYPE all_smi_cpu_core_count gauge\n");
        template.push_str(&format!(
            "all_smi_cpu_core_count{{instance=\"{}\"}} {}\n",
            self.instance_name, cpu.core_count
        ));

        template.push_str("# HELP all_smi_cpu_model CPU model name\n");
        template.push_str("# TYPE all_smi_cpu_model info\n");
        template.push_str(&format!(
            "all_smi_cpu_model{{instance=\"{}\", model=\"{}\"}} 1\n",
            self.instance_name, cpu.model
        ));

        template.push_str("# HELP all_smi_cpu_frequency_mhz CPU frequency in MHz\n");
        template.push_str("# TYPE all_smi_cpu_frequency_mhz gauge\n");
        template.push_str(&format!(
            "all_smi_cpu_frequency_mhz{{instance=\"{}\"}} {}\n",
            self.instance_name, cpu.frequency_mhz
        ));

        template.push_str("# HELP all_smi_cpu_temperature_celsius CPU temperature in celsius\n");
        template.push_str("# TYPE all_smi_cpu_temperature_celsius gauge\n");
        if let Some(temp) = cpu.temperature_celsius {
            template.push_str(&format!(
                "all_smi_cpu_temperature_celsius{{instance=\"{}\"}} {temp}\n",
                self.instance_name
            ));
        }

        // Memory metrics
        template.push_str("# HELP all_smi_memory_used_bytes System memory used in bytes\n");
        template.push_str("# TYPE all_smi_memory_used_bytes gauge\n");
        template.push_str(&format!(
            "all_smi_memory_used_bytes{{instance=\"{}\"}} {{{{MEM_USED}}}}\n",
            self.instance_name
        ));

        template.push_str("# HELP all_smi_memory_total_bytes System memory total in bytes\n");
        template.push_str("# TYPE all_smi_memory_total_bytes gauge\n");
        template.push_str(&format!(
            "all_smi_memory_total_bytes{{instance=\"{}\"}} {}\n",
            self.instance_name, memory.total_bytes
        ));
    }

    /// Render dynamic values for AMD GPUs
    pub fn render_amd_response(
        &self,
        template: &str,
        gpus: &[GpuMetrics],
        cpu: &CpuMetrics,
        memory: &MemoryMetrics,
    ) -> String {
        let mut response = template.to_string();

        // Create a single RNG instance outside the loop for better performance
        let mut rng = rng();

        // Replace GPU metrics
        for (i, gpu) in gpus.iter().enumerate() {
            response = response
                .replace(
                    &format!("{{{{UTIL_{i}}}}}"),
                    &format!("{:.2}", gpu.utilization),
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
                // Whole watts: both the gpu_metrics and the hwmon path
                // hand the plugin integer watts.
                .replace(
                    &format!("{{{{POWER_{i}}}}}"),
                    &format!("{:.0}", gpu.power_consumption_watts),
                )
                .replace(&format!("{{{{FREQ_{i}}}}}"), &gpu.frequency_mhz.to_string());

            // Fan speed based on temperature thresholds (cards with a fan only)
            let fan_placeholder = format!("{{{{FAN_{i}}}}}");
            if response.contains(&fan_placeholder) {
                let fan_rpm = calculate_fan_rpm(gpu.temperature_celsius, &mut rng);
                response = response.replace(&fan_placeholder, &fan_rpm.to_string());
            }
        }

        // Replace CPU and memory metrics
        response = response
            .replace("{{CPU_UTIL}}", &format!("{:.2}", cpu.utilization))
            .replace("{{MEM_USED}}", &memory.used_bytes.to_string());

        response
    }
}

/// CPU metrics for the `MockGenerator` entry points.
fn sample_cpu(utilization: f32) -> CpuMetrics {
    CpuMetrics {
        model: "AMD EPYC 7763".to_string(),
        utilization,
        socket_count: 2,
        core_count: 128,
        thread_count: 256,
        frequency_mhz: 2450,
        temperature_celsius: Some(65),
        power_consumption_watts: Some(280.0),
        socket_utilizations: vec![utilization, utilization],
        p_core_count: None,
        e_core_count: None,
        gpu_core_count: None,
        p_core_utilization: None,
        e_core_utilization: None,
        p_cluster_frequency_mhz: None,
        e_cluster_frequency_mhz: None,
        per_core_utilization: vec![],
    }
}

impl MockGenerator for AmdGpuMockGenerator {
    fn generate(&self, config: &MockConfig) -> MockResult<MockData> {
        self.validate_config(config)?;

        // Use a single RNG instance for better performance
        let mut rng = rng();
        let memory_total_bytes = amd_memory_total_bytes(&self.gpu_name);
        // Max 80% usage, divided first to avoid overflow
        let memory_used_max = (memory_total_bytes / 10).saturating_mul(8);

        let gpus: Vec<GpuMetrics> = (0..config.device_count)
            .map(|i| {
                let utilization = rng.random_range(0.0..100.0);
                GpuMetrics {
                    uuid: amd_uuid(i),
                    utilization,
                    memory_used_bytes: rng
                        .random_range(1_000_000_000..memory_used_max.max(2_000_000_000)),
                    memory_total_bytes,
                    temperature_celsius: amd_temperature_celsius(utilization, &mut rng),
                    power_consumption_watts: amd_power_watts(utilization, &mut rng),
                    frequency_mhz: rng.random_range(1500..2100),
                    ane_utilization_watts: 0.0,
                    thermal_pressure_level: None,
                }
            })
            .collect();

        let cpu = sample_cpu(rng.random_range(10.0..90.0));

        let memory = MemoryMetrics {
            total_bytes: 1099511627776, // 1TB
            used_bytes: rng.random_range(10_000_000_000..500_000_000_000),
            available_bytes: rng.random_range(100_000_000_000..600_000_000_000),
            free_bytes: rng.random_range(50_000_000_000..400_000_000_000),
            cached_bytes: rng.random_range(10_000_000_000..100_000_000_000),
            buffers_bytes: rng.random_range(1_000_000_000..10_000_000_000),
            swap_total_bytes: 0,
            swap_used_bytes: 0,
            swap_free_bytes: 0,
            utilization: rng.random_range(10.0..90.0),
        };

        // Build and render template
        let template = self.build_amd_template(&gpus, &cpu, &memory);
        let response = self.render_amd_response(&template, &gpus, &cpu, &memory);

        Ok(MockData {
            response,
            content_type: "text/plain; version=0.0.4".to_string(),
            timestamp: chrono::Utc::now(),
            platform: MockPlatform::AmdGpu,
        })
    }

    fn generate_template(&self, config: &MockConfig) -> MockResult<String> {
        self.validate_config(config)?;

        // Generate sample metrics for template
        let memory_total_bytes = amd_memory_total_bytes(&self.gpu_name);
        let gpus: Vec<GpuMetrics> = (0..config.device_count)
            .map(|i| GpuMetrics {
                uuid: amd_uuid(i),
                utilization: 0.0,
                memory_used_bytes: 0,
                memory_total_bytes,
                temperature_celsius: 0,
                power_consumption_watts: 0.0,
                frequency_mhz: 0,
                ane_utilization_watts: 0.0,
                thermal_pressure_level: None,
            })
            .collect();

        let cpu = sample_cpu(0.0);

        let memory = MemoryMetrics {
            total_bytes: 1099511627776,
            used_bytes: 0,
            available_bytes: 1099511627776,
            free_bytes: 1099511627776,
            cached_bytes: 0,
            buffers_bytes: 0,
            swap_total_bytes: 0,
            swap_used_bytes: 0,
            swap_free_bytes: 0,
            utilization: 0.0,
        };

        Ok(self.build_amd_template(&gpus, &cpu, &memory))
    }

    fn render(&self, template: &str, config: &MockConfig) -> MockResult<String> {
        self.validate_config(config)?;

        // This would use actual dynamic values in production
        Ok(template.to_string())
    }

    fn platform(&self) -> MockPlatform {
        MockPlatform::AmdGpu
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::constants::DEFAULT_AMD_GPU_NAME;

    fn value(line: &str) -> f64 {
        line.rsplit(' ').next().unwrap().parse().unwrap()
    }

    /// Render two devices the way the mock server does: GPUs, CPU and
    /// memory from the generator, then this template.
    fn rendered(gpu_name: Option<&str>) -> String {
        use crate::mock::generator::{
            generate_cpu_metrics, generate_gpus, generate_memory_metrics,
        };
        use crate::mock::metrics::PlatformType;

        let name = gpu_name.unwrap_or(DEFAULT_AMD_GPU_NAME);
        let mut gpus = generate_gpus(name, &PlatformType::AmdGpu);
        gpus.truncate(2);
        let cpu = generate_cpu_metrics(&PlatformType::AmdGpu);
        let memory = generate_memory_metrics();
        let generator = AmdGpuMockGenerator::new(Some(name.to_string()), "node-0001".to_string());
        let template = generator.build_amd_template(&gpus, &cpu, &memory);
        generator.render_amd_response(&template, &gpus, &cpu, &memory)
    }

    /// The `MockGenerator` entry point renders the same shape.
    #[test]
    fn amd_mock_generator_trait_renders_without_placeholders() {
        let generator = AmdGpuMockGenerator::new(None, "node-0001".to_string());
        let config = MockConfig {
            platform: MockPlatform::AmdGpu,
            device_count: 2,
            ..Default::default()
        };
        let out = generator.generate(&config).unwrap().response;
        assert!(!out.contains("{{"), "unfilled placeholder:\n{out}");
        assert!(out.contains("gpu_uuid=\"GPU-0000:0c:00.0\""));
    }

    /// The same series the real exporter emits for an MI300X host, and none
    /// of the ones it does not.
    #[test]
    fn amd_mock_emits_the_real_exporter_series() {
        let out = rendered(None);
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
            "all_smi_gpu_clock_memory_current_mhz{",
        ] {
            assert!(out.contains(name), "missing {name}");
        }
        for name in [
            "all_smi_amd_rocm_version{",
            "all_smi_ane_power_watts{",
            "all_smi_gpu_fan_speed_rpm{",
            "all_smi_gpu_power_limit_max_watts{",
            "all_smi_gpu_power_limit_current_watts{",
            "all_smi_gpu_performance_state{",
            "all_smi_gpu_temperature_threshold_",
        ] {
            assert!(!out.contains(name), "unexpected {name}");
        }
    }

    /// Identity labels: the host as `instance`, `GPU-<pci>` as the UUID,
    /// the plugin's detail keys sorted, and no per-poll key on the info line.
    #[test]
    fn amd_mock_gpu_info_carries_the_plugin_detail_labels() {
        let out = rendered(None);
        let info = out
            .lines()
            .find(|l| l.starts_with("all_smi_gpu_info{") && l.contains("gpu_index=\"1\""))
            .unwrap();
        assert!(info.starts_with(&format!(
            "all_smi_gpu_info{{gpu=\"{DEFAULT_AMD_GPU_NAME}\", instance=\"node-0001\", \
             gpu_uuid=\"GPU-0000:0d:00.0\", gpu_index=\"1\", type=\"GPU\", asic_name="
        )));
        assert!(info.contains("pci_bus=\"0000:0d:00.0\""));
        assert!(info.contains("lib_name=\"ROCm\""));
        assert!(info.contains("power_cap__max_=\"750 W\""));
        for volatile in [
            "pcie_gen_current",
            "pcie_width_current",
            "clock_memory_current",
            "fan_speed",
        ] {
            assert!(!info.contains(volatile), "volatile {volatile} on {info}");
        }

        let start = info.find("type=\"GPU\", ").unwrap() + "type=\"GPU\", ".len();
        let keys: Vec<&str> = info[start..]
            .split("\", ")
            .map(|kv| kv.split('=').next().unwrap())
            .collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
    }

    /// The default MI300X reports its usable VRAM, and power and junction
    /// temperature stay within the measured idle-to-full-load envelope.
    #[test]
    fn amd_mock_values_stay_in_the_mi300x_envelope() {
        let out = rendered(None);
        for line in out.lines() {
            if line.starts_with("all_smi_gpu_memory_total_bytes{") {
                assert_eq!(value(line) as u64, AMD_MI300X_VRAM_BYTES);
            } else if line.starts_with("all_smi_gpu_power_consumption_watts{") {
                assert!((100.0..=750.0).contains(&value(line)), "{line}");
            } else if line.starts_with("all_smi_gpu_temperature_celsius{") {
                assert!((30.0..=95.0).contains(&value(line)), "{line}");
            }
        }
    }

    /// A Radeon card has a fan, and a size in the name sets the total.
    #[test]
    fn amd_mock_radeon_override_reports_fan_and_named_memory() {
        let out = rendered(Some("AMD Radeon RX 7900 XTX 24GB"));
        assert!(!out.contains("{{"), "unfilled placeholder:\n{out}");
        let fans = out
            .lines()
            .filter(|l| l.starts_with("all_smi_gpu_fan_speed_rpm{"))
            .count();
        assert_eq!(fans, 2);
        assert_eq!(
            amd_memory_total_bytes("AMD Radeon RX 7900 XTX 24GB"),
            24 * 1024 * 1024 * 1024
        );
    }

    /// `--platform amd` (an NVIDIA GPU host with an AMD CPU) serves the
    /// NVIDIA template, and it must come out rendered.
    #[test]
    fn amd_cpu_platform_renders_every_placeholder() {
        use crate::mock::metrics::PlatformType;
        use crate::mock::node::MockNode;

        let mut node = MockNode::new(
            "node-0001".to_string(),
            crate::mock::constants::DEFAULT_NVIDIA_GPU_NAME.to_string(),
            PlatformType::Amd,
        );
        node.update();
        let out = node.get_response();
        assert!(out.contains("all_smi_gpu_utilization{"));
        assert!(!out.contains("{{"), "unfilled placeholder:\n{out}");
    }
}
