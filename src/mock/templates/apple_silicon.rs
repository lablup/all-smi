//! Apple Silicon GPU mock template generator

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

use super::host_metrics::{
    APPLE_SILICON_CPU, HostMemory, add_cpu_metrics, add_memory_metrics, render_cpu_metrics,
    render_memory_metrics,
};
use crate::mock::metrics::{CpuMetrics, GpuMetrics, MemoryMetrics, PlatformType};
use all_smi::traits::mock_generator::{
    MockConfig, MockData, MockGenerator, MockPlatform, MockResult,
};

/// UUID the native reader gives the single Apple Silicon GPU row (it has no
/// hardware UUID to report).
pub const APPLE_GPU_UUID: &str = "AppleSiliconGPU";

/// Metal version the reader derives from macOS 13-25 (`Metal 3`); the
/// `lib_version` label carries it without the `Metal ` prefix.
const APPLE_METAL_VERSION: &str = "3";

/// GPU DVFS range of the M-series GPU, from the frequency table the IOReport
/// residency tests use (`396, 720, 1398` MHz).
const APPLE_GPU_MIN_MHZ: f64 = 396.0;
const APPLE_GPU_MAX_MHZ: f64 = 1398.0;

/// Swap file the mock gives every Mac. macOS grows swap on demand through
/// `dynamic_pager`; a fixed file keeps the swap row demoable (issue #220).
const APPLE_SWAP_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Apple Silicon GPU mock generator.
///
/// The exposition mirrors what a real Mac serves from `all-smi api`: one GPU
/// row built by `src/device/readers/apple_silicon_native.rs` (name
/// `Apple <chip> GPU`, uuid `AppleSiliconGPU`, the host as `instance`), the
/// Apple series of `src/api/metrics/gpu.rs` (ANE, thermal pressure,
/// combined power), the macOS CPU reader's P/E cluster and tier series, the
/// unified memory figures (the GPU row's memory is the system memory), and
/// the native chassis reader's power breakdown. Combined power and the
/// chassis total equal CPU + GPU + ANE power, as on the real reader.
pub struct AppleSiliconMockGenerator {
    /// Name override; when it does not name an Apple part, the GPU name is
    /// derived from the CPU brand the way the reader does it.
    gpu_name: String,
    instance_name: String,
}

/// The live values of one tick, computed once so every series that shares
/// a source agrees.
struct AppleSample {
    gpu_utilization: f64,
    gpu_power_watts: f64,
    gpu_frequency_mhz: u32,
    gpu_temperature: u32,
    ane_power_mw: f64,
    cpu_power_watts: f64,
    thermal_pressure: String,
}

impl AppleSample {
    fn new(gpu: &GpuMetrics, cpu: &CpuMetrics) -> Self {
        let gpu_utilization = f64::from(gpu.utilization).clamp(0.0, 100.0);
        let load = gpu_utilization / 100.0;
        // Modelling choice: GPU power scales with the core count, about 1 W
        // per core at full load. Idle is tens of milliwatts, as in the M1
        // Ultra power tests.
        let gpu_cores = f64::from(cpu.gpu_core_count.unwrap_or(10));
        let gpu_power_watts = 0.05 + load * gpu_cores;
        let gpu_frequency_mhz =
            (APPLE_GPU_MIN_MHZ + load * (APPLE_GPU_MAX_MHZ - APPLE_GPU_MIN_MHZ)).round() as u32;
        // ANE power in milliwatts, rounded to 0.1 mW so the watt series is
        // exactly the milliwatt series divided by 1000.
        let ane_power_mw = (f64::from(gpu.ane_utilization_watts) * 10_000.0).round() / 10.0;
        let p_cores = f64::from(cpu.p_core_count.unwrap_or(0));
        let e_cores = f64::from(cpu.e_core_count.unwrap_or(0));
        let p_util = f64::from(cpu.p_core_utilization.unwrap_or(0.0)) / 100.0;
        let e_util = f64::from(cpu.e_core_utilization.unwrap_or(0.0)) / 100.0;
        // Modelling choice: about 3 W per busy P-core and 0.5 W per busy
        // E-core.
        let cpu_power_watts = 0.2 + p_util * p_cores * 3.0 + e_util * e_cores * 0.5;
        Self {
            gpu_utilization,
            gpu_power_watts,
            gpu_frequency_mhz,
            gpu_temperature: gpu.temperature_celsius,
            ane_power_mw,
            cpu_power_watts,
            thermal_pressure: gpu
                .thermal_pressure_level
                .clone()
                .unwrap_or_else(|| "Nominal".to_string()),
        }
    }

    fn ane_power_watts(&self) -> f64 {
        self.ane_power_mw / 1000.0
    }

    /// CPU + GPU + ANE, the reader's `combined_power_mw` in watts.
    fn combined_power_watts(&self) -> f64 {
        self.cpu_power_watts + self.gpu_power_watts + self.ane_power_watts()
    }
}

/// Unified memory of the chip the mock CPU names: one configuration each
/// of the generator's chips is sold with (a modelling choice; the real
/// reader reports whatever the Mac has).
fn apple_unified_memory_bytes(cpu_model: &str) -> u64 {
    const GIB: u64 = 1024 * 1024 * 1024;
    let gib = if cpu_model.contains("Max") || cpu_model.contains("Ultra") {
        64
    } else if cpu_model.contains("Pro") {
        32
    } else if cpu_model.contains("M1") {
        16
    } else {
        24
    };
    gib * GIB
}

/// The mock memory state rescaled onto the Mac's unified memory, as the
/// macOS memory reader reports it (no buffers or cache figure).
fn apple_host_memory(cpu: &CpuMetrics, memory: &MemoryMetrics) -> HostMemory {
    let total = apple_unified_memory_bytes(&cpu.model);
    let utilization = f64::from(memory.utilization).clamp(0.0, 100.0);
    let used = (total as f64 * utilization / 100.0) as u64;
    let available = total - used.min(total);
    let free_ratio = if memory.available_bytes > 0 {
        (memory.free_bytes as f64 / memory.available_bytes as f64).clamp(0.0, 1.0)
    } else {
        0.0
    };
    // Swap fills only once memory runs short, the way macOS pages out.
    let swap_used =
        (APPLE_SWAP_BYTES as f64 * ((utilization - 70.0) / 60.0).clamp(0.0, 0.5)) as u64;
    HostMemory {
        total_bytes: total,
        used_bytes: used,
        available_bytes: available,
        free_bytes: (available as f64 * free_ratio) as u64,
        utilization,
        swap_total_bytes: APPLE_SWAP_BYTES,
        swap_used_bytes: swap_used,
        buffers_bytes: 0,
        cached_bytes: 0,
    }
}

impl AppleSiliconMockGenerator {
    pub fn new(gpu_name: Option<String>, instance_name: String) -> Self {
        Self {
            gpu_name: gpu_name.unwrap_or_default(),
            instance_name,
        }
    }

    /// `Apple <chip> GPU`, derived from the CPU brand like
    /// `get_gpu_name_and_version` does, unless an Apple name was given.
    fn device_name(&self, cpu: &CpuMetrics) -> String {
        if self.gpu_name.starts_with("Apple") {
            self.gpu_name.clone()
        } else {
            format!("{} GPU", cpu.model)
        }
    }

    fn gpu_labels(&self, cpu: &CpuMetrics) -> String {
        format!(
            "gpu=\"{}\", instance=\"{}\", gpu_uuid=\"{APPLE_GPU_UUID}\", gpu_index=\"0\"",
            self.device_name(cpu),
            self.instance_name
        )
    }

    /// Build the GPU, CPU and memory part of the exposition. Disk and
    /// chassis follow, in the real exporter order, through
    /// [`Self::add_chassis_metrics`] after the shared disk block.
    ///
    /// A Mac has exactly one GPU row, so only the first entry of `gpus`
    /// is used.
    pub fn build_apple_template(
        &self,
        gpus: &[GpuMetrics],
        cpu: &CpuMetrics,
        memory: &MemoryMetrics,
    ) -> String {
        let mut template = String::with_capacity(8192);
        if !gpus.is_empty() {
            self.add_gpu_metrics(&mut template, cpu);
        }
        add_cpu_metrics(&mut template, &self.instance_name, cpu, APPLE_SILICON_CPU);
        add_memory_metrics(
            &mut template,
            &self.instance_name,
            &apple_host_memory(cpu, memory),
        );
        template
    }

    fn add_gpu_metrics(&self, template: &mut String, cpu: &CpuMetrics) {
        let labels = self.gpu_labels(cpu);
        let total = apple_unified_memory_bytes(&cpu.model);
        // The GPU row's memory is the unified system memory, so the used
        // figure shares the system memory placeholder.
        let series: [(&str, &str, String); 6] = [
            (
                "all_smi_gpu_utilization",
                "GPU utilization percentage (omitted when the device reports no utilization)",
                "{{APPLE_GPU_UTIL}}".to_string(),
            ),
            (
                "all_smi_gpu_memory_used_bytes",
                "GPU memory used in bytes",
                "{{HOST_MEM_USED}}".to_string(),
            ),
            (
                "all_smi_gpu_memory_total_bytes",
                "GPU memory total in bytes",
                total.to_string(),
            ),
            (
                "all_smi_gpu_temperature_celsius",
                "GPU temperature in celsius (omitted when no sensor reports one)",
                "{{APPLE_GPU_TEMP}}".to_string(),
            ),
            (
                "all_smi_gpu_power_consumption_watts",
                "GPU power consumption in watts (omitted when the device reports no power)",
                "{{APPLE_GPU_POWER}}".to_string(),
            ),
            (
                "all_smi_gpu_frequency_mhz",
                "GPU frequency in MHz (omitted when the device exposes no clock probe)",
                "{{APPLE_GPU_FREQ}}".to_string(),
            ),
        ];
        for (name, help, value) in series {
            push_family(template, name, help);
            template.push_str(&format!("{name}{{{labels}}} {value}\n"));
        }

        push_family(
            template,
            "all_smi_ane_utilization",
            "ANE utilization in mW (omitted when the native metrics source is unavailable)",
        );
        template.push_str(&format!(
            "all_smi_ane_utilization{{{labels}}} {{{{APPLE_ANE_MW}}}}\n"
        ));
        push_family(
            template,
            "all_smi_ane_power_watts",
            "ANE power consumption in watts (omitted when the native metrics source is unavailable)",
        );
        template.push_str(&format!(
            "all_smi_ane_power_watts{{{labels}}} {{{{APPLE_ANE_WATTS}}}}\n"
        ));
        push_family(
            template,
            "all_smi_thermal_pressure_info",
            "Thermal pressure level",
        );
        template.push_str(&format!(
            "all_smi_thermal_pressure_info{{{labels}, level=\"{{{{APPLE_THERMAL}}}}\"}} 1\n"
        ));
        push_family(
            template,
            "all_smi_combined_power_watts",
            "Combined power consumption (CPU + GPU + ANE) in watts",
        );
        template.push_str(&format!(
            "all_smi_combined_power_watts{{{labels}}} {{{{APPLE_COMBINED_POWER}}}}\n"
        ));

        // `all_smi_gpu_info`: the reader's detail keys, sanitized and sorted
        // as the exporter sorts them. `combined_power_mw`, `cpu_temperature`
        // and `gpu_temperature` are volatile and never become labels;
        // `thermal_pressure` is a discrete state and does.
        let detail = [
            ("api", "Native (IOReport/SMC)".to_string()),
            ("architecture", "Apple Silicon".to_string()),
            ("driver_version", format!("Metal {APPLE_METAL_VERSION}")),
            (
                "gpu_core_count",
                cpu.gpu_core_count.unwrap_or(0).to_string(),
            ),
            ("gpu_type", "Integrated".to_string()),
            ("lib_name", "Metal".to_string()),
            ("lib_version", APPLE_METAL_VERSION.to_string()),
            ("native_metrics", "available".to_string()),
            ("thermal_pressure", "{{APPLE_THERMAL}}".to_string()),
        ]
        .iter()
        .filter(|(key, _)| *key != "gpu_core_count" || cpu.gpu_core_count.is_some())
        .map(|(k, v)| format!("{k}=\"{v}\""))
        .collect::<Vec<_>>()
        .join(", ");
        push_family(template, "all_smi_gpu_info", "GPU/NPU device information");
        template.push_str(&format!(
            "all_smi_gpu_info{{{labels}, type=\"GPU\", {detail}}} 1\n"
        ));
    }

    /// The native chassis reader's series: platform identity, total power
    /// (the combined CPU + GPU + ANE figure), thermal pressure and the
    /// three power components.
    pub fn add_chassis_metrics(&self, template: &mut String) {
        let host = format!("hostname=\"{0}\", instance=\"{0}\"", self.instance_name);
        push_family(
            template,
            "all_smi_chassis_info",
            "Chassis/node identification information",
        );
        template.push_str(&format!(
            "all_smi_chassis_info{{{host}, platform=\"Apple Silicon\"}} 1\n"
        ));
        push_family(
            template,
            "all_smi_chassis_power_watts",
            "Total chassis power consumption in watts",
        );
        template.push_str(&format!(
            "all_smi_chassis_power_watts{{{host}}} {{{{APPLE_CHASSIS_POWER}}}}\n"
        ));
        push_family(
            template,
            "all_smi_chassis_thermal_pressure_info",
            "Thermal pressure level (macOS)",
        );
        template.push_str(&format!(
            "all_smi_chassis_thermal_pressure_info{{{host}, level=\"{{{{APPLE_THERMAL}}}}\"}} 1\n"
        ));
        for (name, help, placeholder) in [
            (
                "all_smi_chassis_cpu_power_watts",
                "CPU power consumption in watts",
                "{{APPLE_CHASSIS_CPU_POWER}}",
            ),
            (
                "all_smi_chassis_gpu_power_watts",
                "GPU power consumption in watts",
                "{{APPLE_CHASSIS_GPU_POWER}}",
            ),
            (
                "all_smi_chassis_ane_power_watts",
                "ANE (Apple Neural Engine) power consumption in watts",
                "{{APPLE_CHASSIS_ANE_POWER}}",
            ),
        ] {
            push_family(template, name, help);
            template.push_str(&format!("{name}{{{host}}} {placeholder}\n"));
        }
    }

    /// Render dynamic values for Apple Silicon
    pub fn render_apple_response(
        &self,
        template: &str,
        gpus: &[GpuMetrics],
        cpu: &CpuMetrics,
        memory: &MemoryMetrics,
    ) -> String {
        let mut response = template.to_string();

        if let Some(gpu) = gpus.first() {
            let s = AppleSample::new(gpu, cpu);
            let combined = s.combined_power_watts();
            response = response
                .replace("{{APPLE_GPU_UTIL}}", &format!("{:.2}", s.gpu_utilization))
                .replace("{{APPLE_GPU_TEMP}}", &s.gpu_temperature.to_string())
                .replace("{{APPLE_GPU_POWER}}", &format!("{:.3}", s.gpu_power_watts))
                .replace("{{APPLE_GPU_FREQ}}", &s.gpu_frequency_mhz.to_string())
                .replace("{{APPLE_ANE_MW}}", &format!("{:.1}", s.ane_power_mw))
                .replace(
                    "{{APPLE_ANE_WATTS}}",
                    &format!("{:.4}", s.ane_power_watts()),
                )
                .replace("{{APPLE_THERMAL}}", &s.thermal_pressure)
                .replace("{{APPLE_COMBINED_POWER}}", &format!("{combined:.3}"))
                .replace("{{APPLE_CHASSIS_POWER}}", &format!("{combined:.2}"))
                .replace(
                    "{{APPLE_CHASSIS_CPU_POWER}}",
                    &format!("{:.2}", s.cpu_power_watts),
                )
                .replace(
                    "{{APPLE_CHASSIS_GPU_POWER}}",
                    &format!("{:.2}", s.gpu_power_watts),
                )
                .replace(
                    "{{APPLE_CHASSIS_ANE_POWER}}",
                    &format!("{:.2}", s.ane_power_watts()),
                );
            response = render_cpu_metrics(response, cpu, s.cpu_power_watts);
        } else {
            response = render_cpu_metrics(response, cpu, 0.0);
        }

        render_memory_metrics(response, &apple_host_memory(cpu, memory))
    }
}

fn push_family(template: &mut String, name: &str, help: &str) {
    template.push_str(&format!("# HELP {name} {help}\n"));
    template.push_str(&format!("# TYPE {name} gauge\n"));
}

impl MockGenerator for AppleSiliconMockGenerator {
    fn generate(&self, config: &MockConfig) -> MockResult<MockData> {
        self.validate_config(config)?;

        let platform = PlatformType::Apple;
        let gpus = crate::mock::generator::generate_gpus(&self.gpu_name, &platform);
        let cpu = crate::mock::generator::generate_cpu_metrics(&platform);
        let memory = crate::mock::generator::generate_memory_metrics();

        let mut template = self.build_apple_template(&gpus, &cpu, &memory);
        self.add_chassis_metrics(&mut template);
        let response = self.render_apple_response(&template, &gpus, &cpu, &memory);

        Ok(MockData {
            response,
            content_type: "text/plain; version=0.0.4".to_string(),
            timestamp: jiff::Timestamp::now(),
            platform: MockPlatform::AppleSilicon,
        })
    }

    fn generate_template(&self, config: &MockConfig) -> MockResult<String> {
        self.validate_config(config)?;

        let platform = PlatformType::Apple;
        let gpus = crate::mock::generator::generate_gpus(&self.gpu_name, &platform);
        let cpu = crate::mock::generator::generate_cpu_metrics(&platform);
        let memory = crate::mock::generator::generate_memory_metrics();
        let mut template = self.build_apple_template(&gpus, &cpu, &memory);
        self.add_chassis_metrics(&mut template);
        Ok(template)
    }

    fn render(&self, template: &str, config: &MockConfig) -> MockResult<String> {
        self.validate_config(config)?;

        // This would use actual dynamic values in production
        Ok(template.to_string())
    }

    fn platform(&self) -> MockPlatform {
        MockPlatform::AppleSilicon
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::generator::{generate_cpu_metrics, generate_gpus, generate_memory_metrics};

    fn value(out: &str, prefix: &str) -> f64 {
        let line = out
            .lines()
            .find(|l| l.starts_with(prefix))
            .unwrap_or_else(|| panic!("no line starting with {prefix}\n{out}"));
        line.rsplit(' ').next().unwrap().parse().unwrap()
    }

    fn rendered() -> (String, CpuMetrics) {
        let platform = PlatformType::Apple;
        let gpus = generate_gpus("NVIDIA B200 192GB HBM3", &platform);
        let cpu = generate_cpu_metrics(&platform);
        let memory = generate_memory_metrics();
        let generator = AppleSiliconMockGenerator::new(
            Some("NVIDIA B200 192GB HBM3".to_string()),
            "node-0001".to_string(),
        );
        let mut template = generator.build_apple_template(&gpus, &cpu, &memory);
        generator.add_chassis_metrics(&mut template);
        (
            generator.render_apple_response(&template, &gpus, &cpu, &memory),
            cpu,
        )
    }

    /// The series a real Mac serves are present, with the reader's single
    /// GPU row, and the ones it never serves are absent.
    #[test]
    fn apple_mock_emits_the_real_exporter_series() {
        let (out, cpu) = rendered();
        assert!(!out.contains("{{"), "unfilled placeholder:\n{out}");
        for name in [
            "all_smi_gpu_utilization{",
            "all_smi_ane_utilization{",
            "all_smi_ane_power_watts{",
            "all_smi_thermal_pressure_info{",
            "all_smi_combined_power_watts{",
            "all_smi_gpu_info{",
            "all_smi_cpu_info{",
            "all_smi_cpu_p_core_count{",
            "all_smi_cpu_e_core_count{",
            "all_smi_cpu_gpu_core_count{",
            "all_smi_cpu_p_core_utilization{",
            "all_smi_cpu_e_core_utilization{",
            "all_smi_cpu_p_cluster_frequency_mhz{",
            "all_smi_cpu_e_cluster_frequency_mhz{",
            "all_smi_cpu_tier_core_count{",
            "all_smi_cpu_core_utilization{",
            "all_smi_cpu_power_consumption_watts{",
            "all_smi_memory_available_bytes{",
            "all_smi_swap_total_bytes{",
            "all_smi_chassis_info{",
            "all_smi_chassis_thermal_pressure_info{",
            "all_smi_chassis_cpu_power_watts{",
            "all_smi_chassis_gpu_power_watts{",
            "all_smi_chassis_ane_power_watts{",
        ] {
            assert!(out.contains(name), "missing {name}");
        }
        for name in [
            "all_smi_thermal_pressure_level",
            "all_smi_memory_pressure",
            "all_smi_cpu_cores{",
            "core_type=\"performance\"",
            "all_smi_memory_buffers_bytes",
            "all_smi_memory_cached_bytes",
            "all_smi_gpu_temperature_threshold",
            "all_smi_gpu_performance_state",
            "all_smi_gpu_fan_speed_rpm",
        ] {
            assert!(!out.contains(name), "unexpected {name}");
        }

        let gpu_rows = out
            .lines()
            .filter(|l| l.starts_with("all_smi_gpu_utilization{"))
            .count();
        assert_eq!(gpu_rows, 1, "a Mac has exactly one GPU row");
        let expected = format!(
            "gpu=\"{} GPU\", instance=\"node-0001\", gpu_uuid=\"AppleSiliconGPU\", gpu_index=\"0\"",
            cpu.model
        );
        assert!(out.contains(&expected), "missing {expected}\n{out}");

        let info = out
            .lines()
            .find(|l| l.starts_with("all_smi_gpu_info{"))
            .unwrap();
        assert!(info.contains(
            "type=\"GPU\", api=\"Native (IOReport/SMC)\", architecture=\"Apple Silicon\", driver_version=\"Metal 3\", gpu_core_count="
        ));
        assert!(info.contains(
            "lib_name=\"Metal\", lib_version=\"3\", native_metrics=\"available\", thermal_pressure="
        ));
        for volatile in ["combined_power_mw", "cpu_temperature", "gpu_temperature"] {
            assert!(!info.contains(volatile), "volatile {volatile} on info");
        }
    }

    /// Values that share a source on the real reader agree in the mock.
    #[test]
    fn apple_mock_keeps_the_reader_invariants() {
        let (out, _) = rendered();
        let gpu_w = value(&out, "all_smi_gpu_power_consumption_watts{");
        let ane_mw = value(&out, "all_smi_ane_utilization{");
        let ane_w = value(&out, "all_smi_ane_power_watts{");
        let cpu_w = value(&out, "all_smi_cpu_power_consumption_watts{");
        let combined = value(&out, "all_smi_combined_power_watts{");
        assert!(
            (ane_w * 1000.0 - ane_mw).abs() < 1e-6,
            "{ane_w} W vs {ane_mw} mW"
        );
        assert!((combined - (cpu_w + gpu_w + ane_w)).abs() < 0.01);
        assert!((value(&out, "all_smi_chassis_power_watts{") - combined).abs() < 0.01);
        assert!((value(&out, "all_smi_chassis_cpu_power_watts{") - cpu_w).abs() < 0.01);
        assert!((value(&out, "all_smi_chassis_gpu_power_watts{") - gpu_w).abs() < 0.01);
        assert!((value(&out, "all_smi_chassis_ane_power_watts{") - ane_w).abs() < 0.01);

        // Unified memory: the GPU row reports the system memory.
        assert_eq!(
            value(&out, "all_smi_gpu_memory_total_bytes{"),
            value(&out, "all_smi_memory_total_bytes{")
        );
        assert_eq!(
            value(&out, "all_smi_gpu_memory_used_bytes{"),
            value(&out, "all_smi_memory_used_bytes{")
        );

        // CPU frequency is the mean of the cluster frequencies.
        let p = value(&out, "all_smi_cpu_p_cluster_frequency_mhz{");
        let e = value(&out, "all_smi_cpu_e_cluster_frequency_mhz{");
        let freq = value(&out, "all_smi_cpu_frequency_mhz{");
        assert_eq!(freq, ((p + e) / 2.0).floor());

        // The GPU clock stays in the M-series DVFS range, and power in the
        // SoC envelope rather than a datacenter card's.
        let mhz = value(&out, "all_smi_gpu_frequency_mhz{");
        assert!((APPLE_GPU_MIN_MHZ..=APPLE_GPU_MAX_MHZ).contains(&mhz));
        assert!((0.0..=80.0).contains(&gpu_w), "{gpu_w}");
        assert!((0.0..=80.0).contains(&cpu_w), "{cpu_w}");

        // The three thermal pressure readings carry the same level.
        let level = |prefix: &str| {
            let line = out.lines().find(|l| l.starts_with(prefix)).unwrap();
            let start = line.find("level=\"").unwrap() + 7;
            line[start..start + line[start..].find('"').unwrap()].to_string()
        };
        let gpu_level = level("all_smi_thermal_pressure_info{");
        assert_eq!(gpu_level, level("all_smi_chassis_thermal_pressure_info{"));
        assert!(out.contains(&format!("thermal_pressure=\"{gpu_level}\"")));
        assert!(["Nominal", "Fair", "Serious", "Critical"].contains(&gpu_level.as_str()));
    }

    /// The invariants hold on later ticks too, after the server's update
    /// step has moved every value.
    #[test]
    fn apple_mock_invariants_hold_across_ticks() {
        let platform = PlatformType::Apple;
        let mut gpus = generate_gpus("x", &platform);
        let mut cpu = generate_cpu_metrics(&platform);
        let mut memory = generate_memory_metrics();
        let generator = AppleSiliconMockGenerator::new(None, "n".to_string());
        let mut template = generator.build_apple_template(&gpus, &cpu, &memory);
        generator.add_chassis_metrics(&mut template);
        for _ in 0..20 {
            for gpu in &mut gpus {
                gpu.update(&platform);
            }
            cpu.update();
            memory.update();
            let out = generator.render_apple_response(&template, &gpus, &cpu, &memory);
            assert!(!out.contains("{{"));
            let gpu_w = value(&out, "all_smi_gpu_power_consumption_watts{");
            let ane_w = value(&out, "all_smi_ane_power_watts{");
            let cpu_w = value(&out, "all_smi_cpu_power_consumption_watts{");
            let combined = value(&out, "all_smi_combined_power_watts{");
            assert!((combined - (cpu_w + gpu_w + ane_w)).abs() < 0.01);
            assert!((value(&out, "all_smi_chassis_power_watts{") - combined).abs() < 0.01);
            assert_eq!(
                value(&out, "all_smi_gpu_memory_used_bytes{"),
                value(&out, "all_smi_memory_used_bytes{")
            );
            let used = value(&out, "all_smi_memory_used_bytes{");
            let total = value(&out, "all_smi_memory_total_bytes{");
            assert!(used <= total);
            let util = value(&out, "all_smi_memory_utilization{");
            assert!(
                (used / total * 100.0 - util).abs() < 0.01,
                "{used}/{total} vs {util}"
            );
            let p = value(&out, "all_smi_cpu_p_core_utilization{");
            let tier_p = out
                .lines()
                .find(|l| {
                    l.starts_with("all_smi_cpu_tier_utilization{") && l.contains("cpu_tier=\"P\"")
                })
                .map(|l| l.rsplit(' ').next().unwrap().parse::<f64>().unwrap())
                .unwrap();
            assert_eq!(p, tier_p);
        }
    }

    /// An explicit Apple name is kept verbatim; anything else is replaced
    /// by the name the reader derives from the CPU brand.
    #[test]
    fn apple_mock_derives_the_gpu_name_from_the_cpu_brand() {
        let cpu = generate_cpu_metrics(&PlatformType::Apple);
        let derived = AppleSiliconMockGenerator::new(None, "n".to_string());
        assert_eq!(derived.device_name(&cpu), format!("{} GPU", cpu.model));
        let explicit =
            AppleSiliconMockGenerator::new(Some("Apple M4 Max GPU".to_string()), "n".to_string());
        assert_eq!(explicit.device_name(&cpu), "Apple M4 Max GPU");
    }
}
