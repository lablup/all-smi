//! Furiosa NPU mock template generator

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
    DEFAULT_FURIOSA_FIRMWARE_VERSION, DEFAULT_FURIOSA_NAME, FURIOSA_PES_PER_DEVICE,
};
use crate::mock::metrics::GpuMetrics;
use all_smi::device::common::constants::FURIOSA_HBM3_MEMORY_BYTES;
use all_smi::traits::mock_generator::{
    MockConfig, MockData, MockGenerator, MockPlatform, MockResult,
};
use rand::{RngExt, rng};

/// Furiosa NPU mock generator.
///
/// The exposition mirrors what a real RNGD host serves from
/// `src/api/metrics/gpu.rs` plus `src/api/metrics/npu/furiosa.rs`: the
/// generic `all_smi_gpu_*` series with the host as `instance`,
/// `all_smi_ane_utilization` at 0, `all_smi_gpu_info` carrying the detail
/// labels the furiosa-smi CLI reader writes, `all_smi_furiosa_firmware_info`,
/// and one `all_smi_furiosa_pe_utilization_percent` row per PE. Card
/// utilization is the mean of the per-PE values, as on the real reader.
pub struct FuriosaMockGenerator {
    gpu_name: String,
    instance_name: String,
}

impl FuriosaMockGenerator {
    pub fn new(gpu_name: Option<String>, instance_name: String) -> Self {
        Self {
            gpu_name: gpu_name.unwrap_or_else(|| DEFAULT_FURIOSA_NAME.to_string()),
            instance_name,
        }
    }

    pub fn build_furiosa_template(&self, gpus: &[GpuMetrics]) -> String {
        let mut template = String::with_capacity(8192);

        super::common::add_basic_gpu_metrics(
            &mut template,
            &self.gpu_name,
            &self.instance_name,
            gpus,
        );
        self.add_ane_utilization(&mut template, gpus);
        self.add_gpu_info_metric(&mut template, gpus);
        self.add_firmware_info(&mut template, gpus);
        self.add_pe_utilization(&mut template, gpus);

        super::common::add_system_metrics(&mut template, &self.instance_name);

        template
    }

    /// GPU-family base labels shared by the generic series.
    fn gpu_labels(&self, i: usize, gpu: &GpuMetrics) -> String {
        format!(
            "gpu=\"{}\", instance=\"{}\", gpu_uuid=\"{}\", gpu_index=\"{i}\"",
            self.gpu_name, self.instance_name, gpu.uuid
        )
    }

    /// NPU base labels used by the Furiosa vendor series.
    fn npu_labels(&self, i: usize, gpu: &GpuMetrics) -> String {
        format!(
            "npu=\"{}\", instance=\"{}\", npu_uuid=\"{}\", npu_index=\"{i}\"",
            self.gpu_name, self.instance_name, gpu.uuid
        )
    }

    fn add_ane_utilization(&self, template: &mut String, gpus: &[GpuMetrics]) {
        // The shared exporter emits this for every non-Apple device at 0;
        // `all_smi_ane_power_watts` is Apple-only and stays out.
        template.push_str("# HELP all_smi_ane_utilization ANE utilization in mW\n");
        template.push_str("# TYPE all_smi_ane_utilization gauge\n");
        for (i, gpu) in gpus.iter().enumerate() {
            let labels = self.gpu_labels(i, gpu);
            template.push_str(&format!("all_smi_ane_utilization{{{labels}}} 0\n"));
        }
    }

    /// `all_smi_gpu_info` with `type="NPU"` and the detail keys the
    /// furiosa-smi CLI reader writes for RNGD, sorted as the exporter sorts
    /// them. Per-PE keys are volatile and never appear here.
    fn add_gpu_info_metric(&self, template: &mut String, gpus: &[GpuMetrics]) {
        template.push_str("# HELP all_smi_gpu_info GPU/NPU device information\n");
        template.push_str("# TYPE all_smi_gpu_info gauge\n");
        for (i, gpu) in gpus.iter().enumerate() {
            let base = self.gpu_labels(i, gpu);
            let detail = device_detail(i, gpu)
                .iter()
                .map(|(k, v)| format!("{k}=\"{v}\""))
                .collect::<Vec<_>>()
                .join(", ");
            template.push_str(&format!(
                "all_smi_gpu_info{{{base}, type=\"NPU\", {detail}}} 1\n"
            ));
        }
    }

    fn add_firmware_info(&self, template: &mut String, gpus: &[GpuMetrics]) {
        template.push_str("# HELP all_smi_furiosa_firmware_info Furiosa firmware version\n");
        template.push_str("# TYPE all_smi_furiosa_firmware_info gauge\n");
        for (i, gpu) in gpus.iter().enumerate() {
            let labels = self.npu_labels(i, gpu);
            template.push_str(&format!(
                "all_smi_furiosa_firmware_info{{{labels}, version=\"{DEFAULT_FURIOSA_FIRMWARE_VERSION}\"}} 1\n"
            ));
        }
    }

    fn add_pe_utilization(&self, template: &mut String, gpus: &[GpuMetrics]) {
        const NAME: &str = "all_smi_furiosa_pe_utilization_percent";
        template.push_str(&format!(
            "# HELP {NAME} Furiosa PE utilization percentage, one row per PE\n"
        ));
        template.push_str(&format!("# TYPE {NAME} gauge\n"));
        for (i, gpu) in gpus.iter().enumerate() {
            let labels = self.npu_labels(i, gpu);
            for core in 0..FURIOSA_PES_PER_DEVICE {
                template.push_str(&format!(
                    "{NAME}{{{labels}, pe=\"{core}\"}} {{{{PE_UTIL_{i}_{core}}}}}\n"
                ));
            }
        }
    }

    pub fn render_furiosa_response(&self, template: &str, gpus: &[GpuMetrics]) -> String {
        let mut response = template.to_string();
        let mut rng = rng();

        // Fill the per-PE values first and set the card value to their mean,
        // so the card utilization equals the average of the PE rows exactly
        // as on the real reader. `UTIL_{i}` is consumed here, before the
        // shared renderer would fill it from `gpu.utilization`.
        for (i, gpu) in gpus.iter().enumerate() {
            let pes = pe_utilizations(f64::from(gpu.utilization), &mut rng);
            for (core, pct) in pes.iter().enumerate() {
                response =
                    response.replace(&format!("{{{{PE_UTIL_{i}_{core}}}}}"), &format!("{pct:.2}"));
            }
            let mean = pes.iter().sum::<f64>() / pes.len() as f64;
            response = response.replace(&format!("{{{{UTIL_{i}}}}}"), &format!("{mean:.2}"));
        }

        response = super::common::render_basic_gpu_metrics(response, gpus);
        super::common::render_system_metrics(response)
    }
}

/// The static detail keys the furiosa-smi CLI reader writes for an RNGD
/// device (plus the per-tick `governor`), in label-name order.
fn device_detail(i: usize, gpu: &GpuMetrics) -> Vec<(&'static str, String)> {
    let serial: String = gpu
        .uuid
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(8)
        .collect();
    vec![
        ("architecture", "RNGD".to_string()),
        ("core_count", FURIOSA_PES_PER_DEVICE.to_string()),
        (
            "firmware_version",
            DEFAULT_FURIOSA_FIRMWARE_VERSION.to_string(),
        ),
        ("governor", "OnDemand".to_string()),
        ("memory_bandwidth", "1.63TB/s".to_string()),
        ("on_chip_sram", "256MB".to_string()),
        ("pci_bdf", format!("0000:{:02x}:00.0", 0x17 + i)),
        ("pci_dev", format!("509:{i}")),
        ("pe_count", "64K".to_string()),
        ("serial_number", format!("RNGD{serial}")),
    ]
}

/// Per-PE readings around the card's target utilization. An idle card
/// (target 0) has every PE at 0; a busy one spreads its PEs around the
/// target, each kept in 0..=100 and rounded to two decimals as the reader
/// writes them.
fn pe_utilizations(target: f64, rng: &mut impl RngExt) -> Vec<f64> {
    (0..FURIOSA_PES_PER_DEVICE)
        .map(|_| {
            if target <= 0.0 {
                0.0
            } else {
                let pct = (target + rng.random_range(-15.0..15.0)).clamp(0.0, 100.0);
                (pct * 100.0).round() / 100.0
            }
        })
        .collect()
}

impl MockGenerator for FuriosaMockGenerator {
    fn generate(&self, config: &MockConfig) -> MockResult<MockData> {
        self.validate_config(config)?;

        let gpus =
            super::common::generate_gpu_metrics(config.device_count, FURIOSA_HBM3_MEMORY_BYTES);
        let template = self.build_furiosa_template(&gpus);
        let response = self.render_furiosa_response(&template, &gpus);

        Ok(MockData {
            response,
            content_type: "text/plain; version=0.0.4".to_string(),
            timestamp: chrono::Utc::now(),
            platform: MockPlatform::Custom("Furiosa".to_string()),
        })
    }

    fn generate_template(&self, config: &MockConfig) -> MockResult<String> {
        self.validate_config(config)?;
        let gpus = super::common::generate_empty_gpu_metrics(
            config.device_count,
            FURIOSA_HBM3_MEMORY_BYTES,
        );
        Ok(self.build_furiosa_template(&gpus))
    }

    fn render(&self, template: &str, _config: &MockConfig) -> MockResult<String> {
        Ok(template.to_string())
    }

    fn platform(&self) -> MockPlatform {
        MockPlatform::Custom("Furiosa".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(line: &str) -> f64 {
        line.rsplit(' ').next().unwrap().parse().unwrap()
    }

    fn rendered() -> String {
        let gpus = super::super::common::generate_gpu_metrics(2, FURIOSA_HBM3_MEMORY_BYTES);
        let generator = FuriosaMockGenerator::new(None, "node-0001".to_string());
        let template = generator.build_furiosa_template(&gpus);
        generator.render_furiosa_response(&template, &gpus)
    }

    /// The same series the real exporter emits for an RNGD host, and none
    /// of the ones it does not.
    #[test]
    fn furiosa_mock_emits_the_real_exporter_series() {
        let out = rendered();
        assert!(!out.contains("{{"), "unfilled placeholder:\n{out}");
        for name in [
            "all_smi_gpu_utilization{",
            "all_smi_ane_utilization{",
            "all_smi_gpu_info{",
            "all_smi_furiosa_firmware_info{",
            "all_smi_furiosa_pe_utilization_percent{",
        ] {
            assert!(out.contains(name), "missing {name}");
        }
        for name in [
            "all_smi_ane_power_watts",
            "all_smi_npu_computation_utilization",
            "all_smi_npu_copy_utilization",
            "all_smi_npu_status",
            "all_smi_npu_error_count",
            "all_smi_furiosa_driver_version",
        ] {
            assert!(!out.contains(name), "unexpected {name}");
        }
        assert!(out.contains("instance=\"node-0001\", gpu_uuid="));
        assert!(!out.contains("instance=\"npu0\""));
        let info = out
            .lines()
            .find(|l| l.starts_with("all_smi_gpu_info{"))
            .unwrap();
        assert!(info.contains("type=\"NPU\"") && info.contains("firmware_version="));
        assert!(!info.contains("pe_utilization"));
    }

    /// Card utilization is the mean of the PE rows, as on the real reader.
    #[test]
    fn furiosa_mock_card_utilization_is_the_pe_average() {
        let out = rendered();
        for i in 0..2 {
            let card = out
                .lines()
                .find(|l| {
                    l.starts_with("all_smi_gpu_utilization{")
                        && l.contains(&format!("gpu_index=\"{i}\""))
                })
                .map(value)
                .unwrap();
            let pes: Vec<f64> = out
                .lines()
                .filter(|l| {
                    l.starts_with("all_smi_furiosa_pe_utilization_percent{")
                        && l.contains(&format!("npu_index=\"{i}\""))
                })
                .map(value)
                .collect();
            assert_eq!(pes.len(), FURIOSA_PES_PER_DEVICE);
            let mean = pes.iter().sum::<f64>() / pes.len() as f64;
            assert!((card - mean).abs() < 0.01, "card {card} vs mean {mean}");
            assert!(pes.iter().all(|p| (0.0..=100.0).contains(p)));
        }
    }
}
