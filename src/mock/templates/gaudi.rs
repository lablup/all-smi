//! Intel Gaudi NPU mock template generator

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
    DEFAULT_GAUDI_DRIVER_VERSION, DEFAULT_GAUDI_NAME, GAUDI_MEMORY_MIB, GAUDI_POWER_MAX_WATTS,
};
use crate::mock::metrics::GpuMetrics;
use all_smi::traits::mock_generator::{
    MockConfig, MockData, MockError, MockGenerator, MockPlatform, MockResult,
};

const MIB: u64 = 1024 * 1024;

/// Gaudi HBM in bytes, as the reader converts hl-smi's MiB column.
pub const GAUDI_MEMORY_BYTES: u64 = GAUDI_MEMORY_MIB * MIB;

/// Idle power hl-smi reports for an HL-325L (226 W to 230 W) and the idle
/// AIP temperature (36 C to 39 C), from the repository's hl-smi samples.
const IDLE_POWER_WATTS: f32 = 226.0;
const IDLE_TEMP_CELSIUS: f32 = 36.0;

/// hl-smi model numbers and the names the reader's `map_device_name` gives
/// them, so a `--gpu-name` override keeps a matching `internal_name`.
const INTERNAL_NAMES: &[(&str, &str)] = &[
    ("Intel Gaudi 3 PCIe LP", "HL-325L"),
    ("Intel Gaudi 3 PCIe", "HL-325"),
    ("Intel Gaudi 3 OAM", "HL-328"),
    ("Intel Gaudi 3 UBB", "HL-338"),
    ("Intel Gaudi 3 HLS", "HL-388"),
    ("Intel Gaudi 2 Mezzanine", "HL-200"),
    ("Intel Gaudi 2 PCIe", "HL-205"),
    ("Intel Gaudi 2 OAM", "HL-225"),
    ("Intel Gaudi", "HL-100"),
];

fn internal_name(gpu_name: &str) -> &'static str {
    INTERNAL_NAMES
        .iter()
        .find(|(name, _)| *name == gpu_name)
        .map_or("HL-325L", |(_, internal)| internal)
}

/// Device UUID in hl-smi's serial form (`01P4-HL3090A0-18-U4V193-22-07-00`).
pub fn gaudi_uuid<R: rand::RngExt>(rng: &mut R) -> String {
    format!(
        "01P4-HL3090A0-18-U4V{:03}-{:02}-{:02}-{:02}",
        rng.random_range(0..1000u32),
        rng.random_range(0..100u32),
        rng.random_range(0..100u32),
        rng.random_range(0..100u32)
    )
}

/// Power draw for the given AIP utilization, from the idle draw up to the
/// 850 W limit.
pub fn gaudi_power_watts<R: rand::RngExt>(utilization: f32, rng: &mut R) -> f32 {
    let max = GAUDI_POWER_MAX_WATTS as f32;
    (IDLE_POWER_WATTS + rng.random_range(0.0..5.0) + utilization * 0.01 * (max - IDLE_POWER_WATTS))
        .clamp(IDLE_POWER_WATTS, max)
}

/// AIP temperature for the given utilization.
pub fn gaudi_temperature_celsius<R: rand::RngExt>(utilization: f32, rng: &mut R) -> u32 {
    (IDLE_TEMP_CELSIUS + rng.random_range(0.0..4.0) + utilization * 0.4).clamp(30.0, 95.0) as u32
}

/// One device's hl-smi row: whole percent, whole watts, whole MiB, the
/// granularity hl-smi prints. Every derived value comes from these.
struct Reading {
    utilization: u32,
    used_mib: u64,
    free_mib: u64,
    total_mib: u64,
    power_watts: u32,
    temperature: u32,
}

impl Reading {
    fn of(gpu: &GpuMetrics) -> Self {
        let total_mib = gpu.memory_total_bytes / MIB;
        let used_mib = (gpu.memory_used_bytes / MIB).min(total_mib);
        Self {
            utilization: gpu.utilization.round().clamp(0.0, 100.0) as u32,
            used_mib,
            free_mib: total_mib - used_mib,
            total_mib,
            power_watts: (gpu.power_consumption_watts.round() as u32).min(GAUDI_POWER_MAX_WATTS),
            temperature: gpu.temperature_celsius,
        }
    }

    fn used_bytes(&self) -> u64 {
        self.used_mib * MIB
    }

    fn total_bytes(&self) -> u64 {
        self.total_mib * MIB
    }

    /// `all_smi_gaudi_memory_utilization_percent`, computed as the exporter
    /// computes it.
    fn memory_percent(&self) -> f64 {
        if self.total_mib == 0 {
            0.0
        } else {
            self.used_bytes() as f64 / self.total_bytes() as f64 * 100.0
        }
    }

    /// `all_smi_gaudi_power_utilization_percent`, computed as the exporter
    /// computes it.
    fn power_percent(&self) -> f64 {
        f64::from(self.power_watts) / f64::from(GAUDI_POWER_MAX_WATTS) * 100.0
    }
}

/// Intel Gaudi NPU mock generator.
///
/// The exposition mirrors what a real hl-smi host serves: the generic
/// `all_smi_gpu_*` series from `src/api/metrics/gpu.rs` with the host as
/// `instance` (no frequency, which hl-smi does not report, and the free
/// memory gauge the reader feeds), `all_smi_gpu_info` with `type="NPU"` and
/// the reader's static detail labels, `all_smi_gpu_power_limit_max_watts`,
/// and the `all_smi_gaudi_*` vendor series from
/// `src/api/metrics/npu/gaudi.rs`.
pub struct GaudiMockGenerator {
    gpu_name: String,
    instance_name: String,
}

impl GaudiMockGenerator {
    pub fn new(gpu_name: Option<String>, instance_name: String) -> Self {
        Self {
            gpu_name: gpu_name.unwrap_or_else(|| DEFAULT_GAUDI_NAME.to_string()),
            instance_name,
        }
    }

    pub fn build_gaudi_template(&self, gpus: &[GpuMetrics]) -> String {
        let mut template = String::with_capacity(16384);

        self.add_gpu_metrics(&mut template, gpus);
        self.add_vendor_metrics(&mut template, gpus);

        // System metrics
        super::common::add_system_metrics(&mut template, &self.instance_name);

        template
    }

    /// GPU-family base labels used by the generic series.
    fn gpu_labels(&self, i: usize, gpu: &GpuMetrics) -> String {
        format!(
            "gpu=\"{}\", instance=\"{}\", gpu_uuid=\"{}\", gpu_index=\"{i}\"",
            self.gpu_name, self.instance_name, gpu.uuid
        )
    }

    /// NPU base labels used by the Gaudi vendor series.
    fn npu_labels(&self, i: usize, gpu: &GpuMetrics) -> String {
        format!(
            "npu=\"{}\", instance=\"{}\", npu_uuid=\"{}\", npu_index=\"{i}\"",
            self.gpu_name, self.instance_name, gpu.uuid
        )
    }

    fn add_family(
        template: &mut String,
        gpus: &[GpuMetrics],
        name: &str,
        help: &str,
        labels: impl Fn(usize, &GpuMetrics) -> String,
        value: impl Fn(usize) -> String,
    ) {
        template.push_str(&format!("# HELP {name} {help}\n"));
        template.push_str(&format!("# TYPE {name} gauge\n"));
        for (i, gpu) in gpus.iter().enumerate() {
            template.push_str(&format!("{name}{{{}}} {}\n", labels(i, gpu), value(i)));
        }
    }

    fn add_gpu_metrics(&self, template: &mut String, gpus: &[GpuMetrics]) {
        let labels = |i: usize, gpu: &GpuMetrics| self.gpu_labels(i, gpu);
        let placeholder = |key: &'static str| move |i: usize| format!("{{{{GAUDI_{key}_{i}}}}}");

        Self::add_family(
            template,
            gpus,
            "all_smi_gpu_utilization",
            "GPU utilization percentage (omitted when the device reports no utilization)",
            labels,
            placeholder("UTIL"),
        );
        Self::add_family(
            template,
            gpus,
            "all_smi_gpu_memory_used_bytes",
            "GPU memory used in bytes",
            labels,
            placeholder("MEM_USED"),
        );
        Self::add_family(
            template,
            gpus,
            "all_smi_gpu_memory_total_bytes",
            "GPU memory total in bytes",
            labels,
            placeholder("MEM_TOTAL"),
        );
        Self::add_family(
            template,
            gpus,
            "all_smi_gpu_memory_free_bytes",
            "GPU memory free in bytes",
            labels,
            placeholder("MEM_FREE"),
        );
        Self::add_family(
            template,
            gpus,
            "all_smi_gpu_temperature_celsius",
            "GPU temperature in celsius (omitted when no sensor reports one)",
            labels,
            placeholder("TEMP"),
        );
        Self::add_family(
            template,
            gpus,
            "all_smi_gpu_power_consumption_watts",
            "GPU power consumption in watts (omitted when the device reports no power)",
            labels,
            placeholder("POWER"),
        );
        // No `all_smi_gpu_frequency_mhz`: the reader sets frequency to 0
        // because hl-smi's CSV has no clock column, and the exporter omits
        // a 0 frequency.
        Self::add_family(
            template,
            gpus,
            "all_smi_ane_utilization",
            "ANE utilization in mW (omitted when the native metrics source is unavailable)",
            labels,
            |_| "0".to_string(),
        );

        template.push_str("# HELP all_smi_gpu_info GPU/NPU device information\n");
        template.push_str("# TYPE all_smi_gpu_info gauge\n");
        for (i, gpu) in gpus.iter().enumerate() {
            let base = self.gpu_labels(i, gpu);
            let detail = self
                .device_detail(i)
                .iter()
                .map(|(k, v)| format!("{k}=\"{v}\""))
                .collect::<Vec<_>>()
                .join(", ");
            template.push_str(&format!(
                "all_smi_gpu_info{{{base}, type=\"NPU\", {detail}}} 1\n"
            ));
        }

        Self::add_family(
            template,
            gpus,
            "all_smi_gpu_power_limit_max_watts",
            "Maximum power limit in watts",
            labels,
            |_| GAUDI_POWER_MAX_WATTS.to_string(),
        );
    }

    /// The static detail keys the hl-smi reader writes, under their
    /// sanitized label names, in label-name order. `Current Power`,
    /// `Used Memory` and the free-memory key are volatile and stay off.
    fn device_detail(&self, i: usize) -> Vec<(&'static str, String)> {
        let mut detail = vec![
            ("device_index", i.to_string()),
            ("internal_name", internal_name(&self.gpu_name).to_string()),
            ("lib_name", "Habana".to_string()),
            ("lib_version", DEFAULT_GAUDI_DRIVER_VERSION.to_string()),
            ("max_power", format!("{GAUDI_POWER_MAX_WATTS} W")),
            ("power_limit_max", GAUDI_POWER_MAX_WATTS.to_string()),
            ("total_memory", format!("{GAUDI_MEMORY_MIB} MiB")),
        ];
        detail.sort();
        detail
    }

    fn add_vendor_metrics(&self, template: &mut String, gpus: &[GpuMetrics]) {
        let labels = |i: usize, gpu: &GpuMetrics| self.npu_labels(i, gpu);
        let placeholder = |key: &'static str| move |i: usize| format!("{{{{GAUDI_{key}_{i}}}}}");
        let internal = internal_name(&self.gpu_name);

        Self::add_family(
            template,
            gpus,
            "all_smi_gaudi_device_info",
            "Intel Gaudi device information",
            labels,
            |_| "1".to_string(),
        );
        Self::add_family(
            template,
            gpus,
            "all_smi_gaudi_internal_name_info",
            "Intel Gaudi internal device name",
            |i, gpu| format!("{}, internal_name=\"{internal}\"", self.npu_labels(i, gpu)),
            |_| "1".to_string(),
        );
        Self::add_family(
            template,
            gpus,
            "all_smi_gaudi_driver_info",
            "Intel Gaudi (Habana) driver version",
            |i, gpu| {
                format!(
                    "{}, version=\"{DEFAULT_GAUDI_DRIVER_VERSION}\"",
                    self.npu_labels(i, gpu)
                )
            },
            |_| "1".to_string(),
        );
        Self::add_family(
            template,
            gpus,
            "all_smi_gaudi_aip_utilization_percent",
            "Gaudi AIP (AI Processor) utilization percentage",
            labels,
            placeholder("UTIL"),
        );
        Self::add_family(
            template,
            gpus,
            "all_smi_gaudi_memory_used_bytes",
            "Gaudi HBM memory used in bytes",
            labels,
            placeholder("MEM_USED"),
        );
        Self::add_family(
            template,
            gpus,
            "all_smi_gaudi_memory_total_bytes",
            "Gaudi HBM total memory in bytes",
            labels,
            placeholder("MEM_TOTAL"),
        );
        Self::add_family(
            template,
            gpus,
            "all_smi_gaudi_memory_utilization_percent",
            "Gaudi HBM memory utilization percentage",
            labels,
            placeholder("MEM_PCT"),
        );
        Self::add_family(
            template,
            gpus,
            "all_smi_gaudi_power_draw_watts",
            "Gaudi current power consumption in watts",
            labels,
            placeholder("POWER"),
        );
        Self::add_family(
            template,
            gpus,
            "all_smi_gaudi_power_max_watts",
            "Gaudi maximum power limit in watts",
            labels,
            |_| GAUDI_POWER_MAX_WATTS.to_string(),
        );
        Self::add_family(
            template,
            gpus,
            "all_smi_gaudi_power_utilization_percent",
            "Gaudi power utilization percentage",
            labels,
            placeholder("POWER_PCT"),
        );
        Self::add_family(
            template,
            gpus,
            "all_smi_gaudi_temperature_celsius",
            "Gaudi AIP temperature in Celsius",
            labels,
            placeholder("TEMP"),
        );
    }

    pub fn render_gaudi_response(&self, template: &str, gpus: &[GpuMetrics]) -> String {
        let mut response = template.to_string();

        for (i, gpu) in gpus.iter().enumerate() {
            let r = Reading::of(gpu);
            let values = [
                ("UTIL", r.utilization.to_string()),
                ("MEM_USED", r.used_bytes().to_string()),
                ("MEM_TOTAL", r.total_bytes().to_string()),
                ("MEM_FREE", (r.free_mib * MIB).to_string()),
                ("TEMP", r.temperature.to_string()),
                ("POWER", r.power_watts.to_string()),
                ("MEM_PCT", r.memory_percent().to_string()),
                ("POWER_PCT", r.power_percent().to_string()),
            ];
            for (key, value) in values {
                response = response.replace(&format!("{{{{GAUDI_{key}_{i}}}}}"), &value);
            }
        }

        super::common::render_system_metrics(response)
    }
}

impl MockGenerator for GaudiMockGenerator {
    fn generate(&self, config: &MockConfig) -> MockResult<MockData> {
        self.validate_config(config)?;

        let mut gpus = super::common::generate_gpu_metrics(config.device_count, GAUDI_MEMORY_BYTES);
        let mut rng = rand::rng();
        for gpu in &mut gpus {
            gpu.uuid = gaudi_uuid(&mut rng);
            gpu.power_consumption_watts = gaudi_power_watts(gpu.utilization, &mut rng);
            gpu.temperature_celsius = gaudi_temperature_celsius(gpu.utilization, &mut rng);
        }
        let template = self.build_gaudi_template(&gpus);
        let response = self.render_gaudi_response(&template, &gpus);

        Ok(MockData {
            response,
            content_type: "text/plain; version=0.0.4".to_string(),
            timestamp: chrono::Utc::now(),
            platform: MockPlatform::Custom("Intel Gaudi".to_string()),
        })
    }

    fn generate_template(&self, config: &MockConfig) -> MockResult<String> {
        self.validate_config(config)?;
        let gpus =
            super::common::generate_empty_gpu_metrics(config.device_count, GAUDI_MEMORY_BYTES);
        Ok(self.build_gaudi_template(&gpus))
    }

    fn render(&self, template: &str, _config: &MockConfig) -> MockResult<String> {
        Ok(template.to_string())
    }

    fn platform(&self) -> MockPlatform {
        MockPlatform::Custom("Intel Gaudi".to_string())
    }

    fn validate_config(&self, config: &MockConfig) -> MockResult<()> {
        if config.device_count == 0 {
            return Err(MockError::ConfigError(
                "Device count must be greater than 0".to_string(),
            ));
        }
        if config.device_count > 8 {
            return Err(MockError::ConfigError(
                "Intel Gaudi mock supports up to 8 devices per node".to_string(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(line: &str) -> f64 {
        line.rsplit(' ').next().unwrap().parse().unwrap()
    }

    /// One scrape the way the mock server serves it, after a few update
    /// ticks so the `update()` arms are exercised too.
    fn rendered() -> String {
        use crate::mock::metrics::PlatformType;
        use crate::mock::node::MockNode;

        let mut node = MockNode::new(
            "node-0001".to_string(),
            DEFAULT_GAUDI_NAME.to_string(),
            PlatformType::Gaudi,
        );
        for _ in 0..3 {
            node.update();
        }
        node.get_response().to_string()
    }

    /// The `MockGenerator` entry point renders the same shape.
    #[test]
    fn gaudi_mock_generator_trait_renders_without_placeholders() {
        let generator = GaudiMockGenerator::new(None, "node-0001".to_string());
        let config = MockConfig {
            device_count: 2,
            ..Default::default()
        };
        let out = generator.generate(&config).unwrap().response;
        assert!(!out.contains("{{"), "unfilled placeholder:\n{out}");
        assert!(out.contains("all_smi_gaudi_power_utilization_percent{"));
    }

    fn series(out: &str, name: &str, i: usize) -> f64 {
        out.lines()
            .find(|l| {
                l.starts_with(&format!("{name}{{"))
                    && (l.contains(&format!("gpu_index=\"{i}\""))
                        || l.contains(&format!("npu_index=\"{i}\"")))
            })
            .map(value)
            .unwrap_or_else(|| panic!("missing {name} for device {i}"))
    }

    #[test]
    fn test_gaudi_generator_creation() {
        let generator = GaudiMockGenerator::new(None, "test-node".to_string());
        assert_eq!(generator.gpu_name, DEFAULT_GAUDI_NAME);
        assert_eq!(generator.instance_name, "test-node");
    }

    #[test]
    fn test_gaudi_generator_custom_name() {
        let generator =
            GaudiMockGenerator::new(Some("Intel Gaudi 2 OAM".to_string()), "n".to_string());
        assert_eq!(generator.gpu_name, "Intel Gaudi 2 OAM");
        let template = generator.build_gaudi_template(
            &super::super::common::generate_empty_gpu_metrics(1, GAUDI_MEMORY_BYTES),
        );
        assert!(template.contains("internal_name=\"HL-225\""));
    }

    /// The same series the real exporter emits for an hl-smi host, and none
    /// of the ones it does not.
    #[test]
    fn gaudi_mock_emits_the_real_exporter_series() {
        let out = rendered();
        assert!(!out.contains("{{"), "unfilled placeholder:\n{out}");
        for name in [
            "all_smi_gpu_utilization{",
            "all_smi_gpu_memory_used_bytes{",
            "all_smi_gpu_memory_total_bytes{",
            "all_smi_gpu_memory_free_bytes{",
            "all_smi_gpu_temperature_celsius{",
            "all_smi_gpu_power_consumption_watts{",
            "all_smi_ane_utilization{",
            "all_smi_gpu_info{",
            "all_smi_gpu_power_limit_max_watts{",
            "all_smi_gaudi_device_info{",
            "all_smi_gaudi_internal_name_info{",
            "all_smi_gaudi_driver_info{",
            "all_smi_gaudi_aip_utilization_percent{",
            "all_smi_gaudi_memory_used_bytes{",
            "all_smi_gaudi_memory_total_bytes{",
            "all_smi_gaudi_memory_utilization_percent{",
            "all_smi_gaudi_power_draw_watts{",
            "all_smi_gaudi_power_max_watts{",
            "all_smi_gaudi_power_utilization_percent{",
            "all_smi_gaudi_temperature_celsius{",
        ] {
            assert!(out.contains(name), "missing {name}");
        }
        for name in [
            "all_smi_gpu_frequency_mhz{",
            "all_smi_gaudi_aip_utilization{",
            "all_smi_gaudi_memory_bandwidth_percent{",
            "all_smi_gaudi_power_efficiency{",
            "all_smi_gaudi_driver_version{",
            "all_smi_ane_power_watts{",
        ] {
            assert!(!out.contains(name), "unexpected {name}");
        }
        let info = out
            .lines()
            .find(|l| l.starts_with("all_smi_gpu_info{"))
            .unwrap();
        assert!(info.starts_with(&format!(
            "all_smi_gpu_info{{gpu=\"{DEFAULT_GAUDI_NAME}\", instance=\"node-0001\", gpu_uuid=\"01P4-HL3090A0-18-U4V"
        )));
        assert!(info.ends_with(
            "type=\"NPU\", device_index=\"0\", internal_name=\"HL-325L\", lib_name=\"Habana\", \
             lib_version=\"1.22.1\", max_power=\"850 W\", power_limit_max=\"850\", \
             total_memory=\"131072 MiB\"} 1"
        ));
    }

    /// The vendor series repeat the generic readings, and the derived
    /// percentages and free memory follow from the whole-unit hl-smi row.
    #[test]
    fn gaudi_mock_derived_values_match_the_exporter() {
        let out = rendered();
        for i in 0..2 {
            let util = series(&out, "all_smi_gpu_utilization", i);
            let used = series(&out, "all_smi_gpu_memory_used_bytes", i);
            let total = series(&out, "all_smi_gpu_memory_total_bytes", i);
            let free = series(&out, "all_smi_gpu_memory_free_bytes", i);
            let power = series(&out, "all_smi_gpu_power_consumption_watts", i);
            let temp = series(&out, "all_smi_gpu_temperature_celsius", i);

            assert_eq!(util.fract(), 0.0);
            assert_eq!(power.fract(), 0.0);
            assert_eq!(total, GAUDI_MEMORY_BYTES as f64);
            assert_eq!(used + free, total);
            assert_eq!(used % MIB as f64, 0.0);
            assert!((226.0..=850.0).contains(&power), "{power}");

            assert_eq!(
                util,
                series(&out, "all_smi_gaudi_aip_utilization_percent", i)
            );
            assert_eq!(used, series(&out, "all_smi_gaudi_memory_used_bytes", i));
            assert_eq!(total, series(&out, "all_smi_gaudi_memory_total_bytes", i));
            assert_eq!(power, series(&out, "all_smi_gaudi_power_draw_watts", i));
            assert_eq!(temp, series(&out, "all_smi_gaudi_temperature_celsius", i));

            let mem_pct = series(&out, "all_smi_gaudi_memory_utilization_percent", i);
            assert!((mem_pct - used / total * 100.0).abs() < 1e-9);
            let power_pct = series(&out, "all_smi_gaudi_power_utilization_percent", i);
            assert!((power_pct - power / 850.0 * 100.0).abs() < 1e-9);
        }
    }

    #[test]
    fn test_gaudi_validation() {
        let generator = GaudiMockGenerator::new(None, "test-node".to_string());

        let valid_config = MockConfig {
            device_count: 8,
            ..Default::default()
        };
        assert!(generator.validate_config(&valid_config).is_ok());

        let invalid_config = MockConfig {
            device_count: 0,
            ..Default::default()
        };
        assert!(generator.validate_config(&invalid_config).is_err());

        let too_many_devices = MockConfig {
            device_count: 16,
            ..Default::default()
        };
        assert!(generator.validate_config(&too_many_devices).is_err());
    }
}
