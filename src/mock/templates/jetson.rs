//! NVIDIA Jetson mock template generator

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

//! The exposition mirrors what a real Jetson host serves from `all-smi api`
//! with the sysfs reader (`src/device/readers/nvidia_jetson.rs`):
//!
//! * exactly one GPU row, `gpu_uuid="JetsonGPU"`, with the host as
//!   `instance` and `all_smi_ane_utilization` at 0;
//! * GPU memory equal to the host's unified memory: the reader reports
//!   `MemTotal` and `MemTotal - MemAvailable` from `/proc/meminfo`, the same
//!   figures the memory exporter publishes;
//! * one `all_smi_dla_utilization` row (base labels only) carrying the sum
//!   of both DLA engines, and no row at all while both are idle, as the
//!   reader returns `None` then;
//! * `all_smi_gpu_info` with `type="GPU"` and the reader's detail labels
//!   (`architecture="Tegra"`, `gpu_type="Integrated"`, CUDA and L4T);
//! * the host CPU and memory families shaped like the Linux CPU reader on
//!   aarch64.
//!
//! No thresholds, P-state, NUMA, GSP, NvLink, MIG or vGPU series: the
//! reader leaves those fields empty. `all_smi_dla_frequency_mhz` is gone
//! too, since this reader never writes the DLA clock key.

use crate::mock::constants::{DEFAULT_JETSON_CUDA_VERSION, DEFAULT_JETSON_L4T_VERSION};
use crate::mock::metrics::{CpuMetrics, GpuMetrics};
use crate::mock::templates::host_metrics::{self, HostMemory};
use crate::mock::templates::nvidia::{LINUX_ARM_CPU, linux_reader_cpu};
use all_smi::traits::mock_generator::{
    MockConfig, MockData, MockGenerator, MockPlatform, MockResult,
};
use rand::{RngExt, rng};

/// The UUID the Jetson reader gives its single GPU row.
pub const JETSON_UUID: &str = "JetsonGPU";

/// Unified memory of a Jetson AGX Orin 64GB module, the `MemTotal` the
/// reader reports as the GPU's total memory.
pub const JETSON_MEMORY_TOTAL_BYTES: u64 = 64 * 1024 * 1024 * 1024;

/// CPU model the Linux reader synthesizes on an AGX Orin: aarch64
/// `/proc/cpuinfo` has no `model name`, so it is built from `CPU
/// implementer` 0x41 (ARM) and `CPU part` 0xd42 (Cortex-A78AE).
pub const JETSON_CPU_MODEL: &str = "ARM ARM Processor (Part: 0xd42)";

/// GPU clock range of an AGX Orin (`gpu.0/cur_freq`), in MHz.
const JETSON_GPU_MIN_MHZ: f32 = 306.0;
const JETSON_GPU_MAX_MHZ: f32 = 1300.0;

/// GPU utilization at or above which the mock keeps the DLAs busy.
const DLA_BUSY_THRESHOLD: f32 = 40.0;

/// Markers around the DLA family in the template, and its value.
const DLA_BEGIN: &str = "{{JETSON_DLA_BEGIN}}";
const DLA_END: &str = "{{JETSON_DLA_END}}";
const DLA_VALUE: &str = "{{JETSON_DLA_VALUE}}";

/// Power of the GPU rail (`in_power0_input`, mW / 1000) at `utilization`:
/// about a watt idle and in the low tens of watts under load, on the scale
/// of a 60 W module rather than a datacenter board.
pub fn jetson_power_watts(utilization: f32, rng: &mut impl RngExt) -> f32 {
    let watts = 1.0 + utilization.clamp(0.0, 100.0) * 0.2 + rng.random_range(-0.5..0.5);
    watts.clamp(0.5, 30.0)
}

/// GPU clock in MHz at `utilization`, inside the module's clock range.
pub fn jetson_frequency_mhz(utilization: f32, rng: &mut impl RngExt) -> u32 {
    let span = JETSON_GPU_MAX_MHZ - JETSON_GPU_MIN_MHZ;
    let mhz = JETSON_GPU_MIN_MHZ
        + span * utilization.clamp(0.0, 100.0) / 100.0
        + rng.random_range(-50.0..50.0);
    mhz.clamp(JETSON_GPU_MIN_MHZ, JETSON_GPU_MAX_MHZ) as u32
}

/// Jetson GPU mock generator
pub struct JetsonMockGenerator {
    gpu_name: String,
    instance_name: String,
}

/// The single row the reader reports: the first mock GPU under the fixed
/// Jetson UUID.
fn jetson_row(gpus: &[GpuMetrics]) -> Option<GpuMetrics> {
    gpus.first().map(|gpu| GpuMetrics {
        uuid: JETSON_UUID.to_string(),
        ..gpu.clone()
    })
}

/// Host memory as `/proc/meminfo` reports it on a Jetson, consistent with
/// the GPU row: the same total, and used = total - available.
fn jetson_host_memory(gpu: Option<&GpuMetrics>) -> HostMemory {
    let total = gpu.map_or(JETSON_MEMORY_TOTAL_BYTES, |g| g.memory_total_bytes);
    let used = gpu.map_or(0, |g| g.memory_used_bytes).min(total);
    let available = total - used;
    HostMemory {
        total_bytes: total,
        used_bytes: used,
        available_bytes: available,
        free_bytes: available * 2 / 5,
        utilization: if total == 0 {
            0.0
        } else {
            used as f64 / total as f64 * 100.0
        },
        swap_total_bytes: 0,
        swap_used_bytes: 0,
        buffers_bytes: total / 64,
        cached_bytes: (total / 16).min(available),
    }
}

impl JetsonMockGenerator {
    pub fn new(gpu_name: Option<String>, instance_name: String) -> Self {
        Self {
            gpu_name: gpu_name
                .unwrap_or_else(|| crate::mock::constants::DEFAULT_JETSON_NAME.to_string()),
            instance_name,
        }
    }

    fn gpu_labels(&self, gpu: &GpuMetrics) -> String {
        format!(
            "gpu=\"{}\", instance=\"{}\", gpu_uuid=\"{}\", gpu_index=\"0\"",
            self.gpu_name, self.instance_name, gpu.uuid
        )
    }

    pub fn build_jetson_template(&self, gpus: &[GpuMetrics], cpu: &CpuMetrics) -> String {
        let mut template = String::with_capacity(6144);
        let row = jetson_row(gpus);

        if let Some(gpu) = &row {
            super::common::add_basic_gpu_metrics(
                &mut template,
                &self.gpu_name,
                &self.instance_name,
                std::slice::from_ref(gpu),
            );

            template.push_str(
                "# HELP all_smi_ane_utilization ANE utilization in mW (omitted when the native metrics source is unavailable)\n",
            );
            template.push_str("# TYPE all_smi_ane_utilization gauge\n");
            template.push_str(&format!(
                "all_smi_ane_utilization{{{}}} 0\n",
                self.gpu_labels(gpu)
            ));

            // The whole DLA family, metadata included, sits between markers
            // so the renderer can drop it while both engines are idle.
            template.push_str(DLA_BEGIN);
            template.push_str("# HELP all_smi_dla_utilization DLA utilization percentage\n");
            template.push_str("# TYPE all_smi_dla_utilization gauge\n");
            template.push_str(&format!(
                "all_smi_dla_utilization{{{}}} {DLA_VALUE}\n",
                self.gpu_labels(gpu)
            ));
            template.push_str(DLA_END);

            self.add_gpu_info_metric(&mut template, gpu);
        }

        host_metrics::add_cpu_metrics(
            &mut template,
            &self.instance_name,
            &linux_reader_cpu(cpu),
            LINUX_ARM_CPU,
        );
        host_metrics::add_memory_metrics(
            &mut template,
            &self.instance_name,
            &jetson_host_memory(row.as_ref()),
        );

        template
    }

    /// `all_smi_gpu_info` with the reader's static detail labels, sorted by
    /// label name. `JetPack Version` is left out: the reader takes it from
    /// `/etc/nv_jetpack_release`, which stock JetPack does not install.
    fn add_gpu_info_metric(&self, template: &mut String, gpu: &GpuMetrics) {
        template.push_str("# HELP all_smi_gpu_info GPU/NPU device information\n");
        template.push_str("# TYPE all_smi_gpu_info gauge\n");
        template.push_str(&format!(
            "all_smi_gpu_info{{{}, type=\"GPU\", architecture=\"Tegra\", \
             cuda_version=\"{DEFAULT_JETSON_CUDA_VERSION}\", gpu_type=\"Integrated\", \
             l4t_version=\"{DEFAULT_JETSON_L4T_VERSION}\", lib_name=\"CUDA\", \
             lib_version=\"{DEFAULT_JETSON_CUDA_VERSION}\"}} 1\n",
            self.gpu_labels(gpu)
        ));
    }

    /// Keep or drop the DLA family for this tick: both engines' loads
    /// summed into one row, or nothing while both are idle.
    fn render_dla_block(mut response: String, gpu: &GpuMetrics, rng: &mut impl RngExt) -> String {
        let (Some(begin), Some(end)) = (response.find(DLA_BEGIN), response.find(DLA_END)) else {
            return response;
        };
        if gpu.utilization < DLA_BUSY_THRESHOLD {
            response.replace_range(begin..end + DLA_END.len(), "");
            return response;
        }
        // Each engine's load has one decimal; round the sum again so the
        // float addition does not print as `134.39999999999998`.
        let mut load = || (rng.random_range(5.0..95.0_f64) * 10.0).round();
        let total = (load() + load()) / 10.0;
        response
            .replace(DLA_BEGIN, "")
            .replace(DLA_END, "")
            .replace(DLA_VALUE, &total.to_string())
    }

    pub fn render_jetson_response(
        &self,
        template: &str,
        gpus: &[GpuMetrics],
        cpu: &CpuMetrics,
    ) -> String {
        let mut response = template.to_string();
        let mut rng = rng();
        let row = jetson_row(gpus);

        if let Some(gpu) = &row {
            // `gpu.0/load` is in tenths of a percent, so the reading has one
            // decimal.
            let util = (f64::from(gpu.utilization.clamp(0.0, 100.0)) * 10.0).round() / 10.0;
            response = response.replace("{{UTIL_0}}", &util.to_string());
            response = Self::render_dla_block(response, gpu, &mut rng);
            response = super::common::render_basic_gpu_metrics(response, std::slice::from_ref(gpu));
        }

        response = host_metrics::render_cpu_metrics(response, &linux_reader_cpu(cpu), 0.0);
        host_metrics::render_memory_metrics(response, &jetson_host_memory(row.as_ref()))
    }
}

impl MockGenerator for JetsonMockGenerator {
    fn generate(&self, config: &MockConfig) -> MockResult<MockData> {
        self.validate_config(config)?;

        use crate::mock::metrics::PlatformType;
        let gpus = crate::mock::generator::generate_gpus(&self.gpu_name, &PlatformType::Jetson);
        let cpu = crate::mock::generator::generate_cpu_metrics(&PlatformType::Jetson);
        let template = self.build_jetson_template(&gpus, &cpu);
        let response = self.render_jetson_response(&template, &gpus, &cpu);

        Ok(MockData {
            response,
            content_type: "text/plain; version=0.0.4".to_string(),
            timestamp: chrono::Utc::now(),
            platform: MockPlatform::Jetson,
        })
    }

    fn generate_template(&self, config: &MockConfig) -> MockResult<String> {
        self.validate_config(config)?;

        use crate::mock::metrics::PlatformType;
        let gpus = super::common::generate_empty_gpu_metrics(
            config.device_count.min(1),
            JETSON_MEMORY_TOTAL_BYTES,
        );
        let cpu = crate::mock::generator::generate_cpu_metrics(&PlatformType::Jetson);
        Ok(self.build_jetson_template(&gpus, &cpu))
    }

    fn render(&self, template: &str, _config: &MockConfig) -> MockResult<String> {
        Ok(template.to_string())
    }

    fn platform(&self) -> MockPlatform {
        MockPlatform::Jetson
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::metrics::PlatformType;

    fn gpus(utilization: f32) -> Vec<GpuMetrics> {
        (0..8)
            .map(|i| GpuMetrics {
                uuid: format!("GPU-{i}"),
                utilization,
                memory_used_bytes: 20 * (1 << 30),
                memory_total_bytes: JETSON_MEMORY_TOTAL_BYTES,
                temperature_celsius: 48,
                power_consumption_watts: 12.5,
                frequency_mhz: 918,
                ane_utilization_watts: 0.0,
                thermal_pressure_level: None,
            })
            .collect()
    }

    fn rendered(utilization: f32) -> String {
        let generator = JetsonMockGenerator::new(None, "node-0001".to_string());
        let gpus = gpus(utilization);
        let cpu = crate::mock::generator::generate_cpu_metrics(&PlatformType::Jetson);
        let template = generator.build_jetson_template(&gpus, &cpu);
        // The template engine renders with a fresh, unnamed generator, so
        // every label must already be in the template.
        JetsonMockGenerator::new(None, String::new()).render_jetson_response(&template, &gpus, &cpu)
    }

    fn sample(out: &str, prefix: &str) -> f64 {
        out.lines()
            .find(|l| l.starts_with(prefix))
            .and_then(|l| l.rsplit(' ').next())
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| panic!("no sample for {prefix} in:\n{out}"))
    }

    /// The same series the real exporter emits for a Jetson host, and none
    /// of the ones it does not.
    #[test]
    fn jetson_mock_emits_the_real_exporter_series() {
        let out = rendered(60.0);
        assert!(!out.contains("{{"), "unfilled placeholder:\n{out}");
        for name in [
            "all_smi_gpu_utilization{",
            "all_smi_gpu_memory_total_bytes{",
            "all_smi_gpu_power_consumption_watts{",
            "all_smi_ane_utilization{",
            "all_smi_dla_utilization{",
            "all_smi_gpu_info{",
            "all_smi_cpu_info{",
            "all_smi_cpu_core_count{",
            "all_smi_cpu_core_utilization{",
            "all_smi_memory_total_bytes{",
            "all_smi_memory_available_bytes{",
        ] {
            assert!(out.contains(name), "missing {name}");
        }
        for name in [
            "all_smi_dla_frequency_mhz",
            "all_smi_cpu_cores{",
            "dla=\"",
            "all_smi_gpu_temperature_threshold_",
            "all_smi_gpu_performance_state",
            "all_smi_gpu_numa_node_id",
            "all_smi_nvlink_",
            "all_smi_gpu_mig_mode",
            "all_smi_vgpu_",
            "all_smi_ane_power_watts",
            "all_smi_swap_",
            "driver_version=",
        ] {
            assert!(!out.contains(name), "unexpected {name}");
        }
        let info = out
            .lines()
            .find(|l| l.starts_with("all_smi_gpu_info{"))
            .unwrap();
        assert!(info.contains(
            "gpu_uuid=\"JetsonGPU\", gpu_index=\"0\", type=\"GPU\", architecture=\"Tegra\", cuda_version=\"12.6\", gpu_type=\"Integrated\", l4t_version=\"R36\", lib_name=\"CUDA\", lib_version=\"12.6\"}"
        ));
        assert!(out.contains("architecture=\"aarch64\", platform_type=\"Arm\""));
        assert!(out.contains(&format!("cpu_model=\"{JETSON_CPU_MODEL}\"")));
    }

    /// The reader pushes exactly one GPU row, whatever the mock holds.
    #[test]
    fn jetson_mock_serves_one_gpu_row() {
        let out = rendered(60.0);
        let rows: Vec<&str> = out
            .lines()
            .filter(|l| l.starts_with("all_smi_gpu_utilization{"))
            .collect();
        assert_eq!(rows.len(), 1, "{out}");
        assert!(rows[0].contains("gpu_uuid=\"JetsonGPU\", gpu_index=\"0\""));
        assert!(rows[0].contains("instance=\"node-0001\""));
        assert!(
            rows[0].ends_with(" 60"),
            "one-decimal utilization: {}",
            rows[0]
        );
    }

    /// GPU memory is the host's unified memory.
    #[test]
    fn jetson_gpu_memory_is_the_host_memory() {
        let out = rendered(60.0);
        assert_eq!(
            sample(&out, "all_smi_gpu_memory_total_bytes{"),
            sample(&out, "all_smi_memory_total_bytes{")
        );
        assert_eq!(
            sample(&out, "all_smi_gpu_memory_used_bytes{"),
            sample(&out, "all_smi_memory_used_bytes{")
        );
        assert_eq!(
            sample(&out, "all_smi_memory_total_bytes{"),
            sample(&out, "all_smi_memory_used_bytes{")
                + sample(&out, "all_smi_memory_available_bytes{")
        );
    }

    /// One DLA row, the sum of both engines and never 0, with base labels
    /// only; no family at all while the engines are idle.
    #[test]
    fn jetson_dla_row_is_the_engine_sum_or_absent() {
        let busy = rendered(60.0);
        let rows: Vec<&str> = busy
            .lines()
            .filter(|l| l.starts_with("all_smi_dla_utilization{"))
            .collect();
        assert_eq!(rows.len(), 1);
        let value = sample(&busy, "all_smi_dla_utilization{");
        assert!(value > 0.0 && value <= 200.0, "{value}");
        assert_eq!(busy.matches("# HELP all_smi_dla_utilization ").count(), 1);

        let idle = rendered(10.0);
        assert!(!idle.contains("all_smi_dla_utilization"), "{idle}");
        assert!(!idle.contains("\n\n"), "blank line left behind:\n{idle}");
    }

    #[test]
    fn jetson_power_and_clock_stay_on_module_scale() {
        let mut rng = rand::rng();
        for util in [0.0, 50.0, 100.0] {
            let watts = jetson_power_watts(util, &mut rng);
            assert!((0.5..=30.0).contains(&watts), "{watts}");
            let mhz = jetson_frequency_mhz(util, &mut rng);
            assert!((306..=1300).contains(&mhz), "{mhz}");
        }
    }
}
