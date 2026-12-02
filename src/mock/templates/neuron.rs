//! AWS Neuron (Trainium / Inferentia) mock metric generator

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

use crate::mock::constants::DEFAULT_NEURON_NAME;
use crate::mock::metrics::GpuMetrics;
use all_smi::traits::mock_generator::{
    MockConfig, MockData, MockGenerator, MockPlatform, MockResult,
};

/// HBM of one Trainium device: `neuron-ls` reports 34359738368 bytes.
const DEVICE_MEMORY_BYTES: u64 = 32 * 1024 * 1024 * 1024;

/// NeuronCores per Trainium device, as reported by `nc_count`.
const NEURONCORES_PER_DEVICE: usize = 2;

/// HBM the reader charges each NeuronCore: an even share of the device.
const NEURONCORE_MEMORY_BYTES: u64 = DEVICE_MEMORY_BYTES / NEURONCORES_PER_DEVICE as u64;

/// Identity the captured `trn1.2xlarge` reports through sysfs, the
/// `neuron` kernel module and `neuron-monitor`'s hardware info.
const ARCHITECTURE: &str = "NDv2";
const INSTANCE_TYPE: &str = "Trn1";
const DRIVER_VERSION: &str = "2.26.5.0";
const NEURON_DEVICE_TYPE: &str = "trainium";
const NEURON_DEVICE_VERSION: &str = "v2";
const NEURONCORE_VERSION: &str = "v2";
const LOGICAL_NEURONCORE_CONFIG: &str = "1";
const CPU_AFFINITY: &str = "0-7";
const NUMA_NODE: &str = "-1";

/// AWS Neuron mock generator.
///
/// The exposition mirrors what a real Trainium1 host with a runtime
/// attached serves from `src/api/metrics/gpu.rs` plus
/// `src/api/metrics/npu/neuron.rs`: one row per NeuronCore, two cores per
/// device, with the host as `instance`; `all_smi_gpu_utilization` from
/// `neuron-monitor` and memory from sysfs; `all_smi_ane_utilization` at 0;
/// `all_smi_gpu_info` with the reader's non-volatile detail keys; and the
/// `all_smi_neuron_*` identity and topology series.
///
/// Deliberately emits **no** temperature, power, or frequency series:
/// Trainium exposes none of the three, and the real exporter omits the
/// series rather than publishing a zero.
///
/// The reader's invariants hold: the uuid is `neuron-<serial>-nc<flat>`,
/// both cores of a device share its serial, BDF and device index, and the
/// per-core memory totals add up to the device's HBM.
pub struct NeuronMockGenerator {
    gpu_name: String,
    instance_name: String,
}

/// `(metric or label name, help or label, value of a core)`.
type CoreFamily = (&'static str, &'static str, fn(&Core) -> String);

/// Identity of one NeuronCore row.
struct Core {
    uuid: String,
    device: usize,
    local: usize,
    flat: usize,
    serial: String,
    bdf: String,
}

/// The NeuronCore at row `i`. Device-level identity comes from the
/// device's first core, so both cores of a device agree on it.
fn core(i: usize, gpus: &[GpuMetrics]) -> Core {
    let device = i / NEURONCORES_PER_DEVICE;
    let first = &gpus[device * NEURONCORES_PER_DEVICE];
    let serial: String = first
        .uuid
        .chars()
        .filter(char::is_ascii_hexdigit)
        .map(|c| c.to_ascii_lowercase())
        .chain(std::iter::repeat('0'))
        .take(16)
        .collect();
    Core {
        uuid: format!("neuron-{serial}-nc{i}"),
        device,
        local: i % NEURONCORES_PER_DEVICE,
        flat: i,
        serial,
        // Device 0 is the captured `trn1.2xlarge` BDF; further devices
        // move to their own bus.
        bdf: format!("0000:{device:02x}:1e.0"),
    }
}

impl NeuronMockGenerator {
    pub fn new(gpu_name: Option<String>, instance_name: String) -> Self {
        Self {
            gpu_name: gpu_name.unwrap_or_else(|| DEFAULT_NEURON_NAME.to_string()),
            instance_name,
        }
    }

    pub fn build_neuron_template(&self, gpus: &[GpuMetrics]) -> String {
        let mut template = String::with_capacity(16 * 1024);
        self.add_core_metrics(&mut template, gpus);
        self.add_ane_utilization(&mut template, gpus);
        self.add_gpu_info_metric(&mut template, gpus);
        self.add_identity_metrics(&mut template, gpus);
        self.add_driver_metrics(&mut template, gpus);
        self.add_topology_metrics(&mut template, gpus);
        super::common::add_system_metrics(&mut template, &self.instance_name);
        template
    }

    fn push_header(template: &mut String, name: &str, help: &str) {
        template.push_str(&format!("# HELP {name} {help}\n# TYPE {name} gauge\n"));
    }

    /// Shared `all_smi_gpu_*` family. Utilization and memory only: the
    /// absent-on-real-hardware metrics are left out on purpose.
    fn add_core_metrics(&self, template: &mut String, gpus: &[GpuMetrics]) {
        let metrics = [
            (
                "all_smi_gpu_utilization",
                "GPU utilization percentage (omitted when the device reports no utilization)",
            ),
            ("all_smi_gpu_memory_used_bytes", "GPU memory used in bytes"),
            (
                "all_smi_gpu_memory_total_bytes",
                "GPU memory total in bytes",
            ),
        ];

        for (metric_name, help_text) in metrics {
            Self::push_header(template, metric_name, help_text);
            for i in 0..gpus.len() {
                let labels = self.gpu_labels(i, gpus);
                let value = match metric_name {
                    "all_smi_gpu_utilization" => format!("{{{{NEURON_UTIL_{i}}}}}"),
                    "all_smi_gpu_memory_used_bytes" => format!("{{{{NEURON_MEM_USED_{i}}}}}"),
                    _ => NEURONCORE_MEMORY_BYTES.to_string(),
                };
                template.push_str(&format!("{metric_name}{{{labels}}} {value}\n"));
            }
        }
    }

    fn add_ane_utilization(&self, template: &mut String, gpus: &[GpuMetrics]) {
        Self::push_header(
            template,
            "all_smi_ane_utilization",
            "ANE utilization in mW (omitted when the native metrics source is unavailable)",
        );
        for i in 0..gpus.len() {
            let labels = self.gpu_labels(i, gpus);
            template.push_str(&format!("all_smi_ane_utilization{{{labels}}} 0\n"));
        }
    }

    /// `all_smi_gpu_info` with `type="NPU"` and the reader's non-volatile
    /// detail keys in label-name order. `power_utilization_raw` is volatile
    /// and never appears; `core_architecture` is left out because its
    /// sysfs value is not on record.
    fn add_gpu_info_metric(&self, template: &mut String, gpus: &[GpuMetrics]) {
        Self::push_header(template, "all_smi_gpu_info", "GPU/NPU device information");
        let device_name = self
            .gpu_name
            .strip_prefix("AWS ")
            .unwrap_or(&self.gpu_name)
            .to_string();
        for i in 0..gpus.len() {
            let c = core(i, gpus);
            let detail = [
                ("architecture", ARCHITECTURE.to_string()),
                ("cpu_affinity", CPU_AFFINITY.to_string()),
                ("device_memory_bytes", DEVICE_MEMORY_BYTES.to_string()),
                ("device_name", device_name.clone()),
                ("driver_version", DRIVER_VERSION.to_string()),
                ("instance_type", INSTANCE_TYPE.to_string()),
                (
                    "logical_neuroncore_config",
                    LOGICAL_NEURONCORE_CONFIG.to_string(),
                ),
                ("memory_usage_source", "sysfs".to_string()),
                ("neuron_device_index", c.device.to_string()),
                ("neuron_device_type", NEURON_DEVICE_TYPE.to_string()),
                ("neuron_device_version", NEURON_DEVICE_VERSION.to_string()),
                ("neuron_version", DRIVER_VERSION.to_string()),
                ("neuroncore_count", NEURONCORES_PER_DEVICE.to_string()),
                ("neuroncore_index", c.flat.to_string()),
                ("neuroncore_local_index", c.local.to_string()),
                ("neuroncore_version", NEURONCORE_VERSION.to_string()),
                ("numa_node", NUMA_NODE.to_string()),
                ("pci_bdf", c.bdf),
                ("serial_number", c.serial),
                ("utilization_source", "neuron-monitor".to_string()),
            ]
            .iter()
            .map(|(k, v)| format!("{k}=\"{v}\""))
            .collect::<Vec<_>>()
            .join(", ");
            let base = self.gpu_labels(i, gpus);
            template.push_str(&format!(
                "all_smi_gpu_info{{{base}, type=\"NPU\", {detail}}} 1\n"
            ));
        }
    }

    /// Device identity: PCI BDF, hardware serial, architecture, and the
    /// instance type the driver reports.
    fn add_identity_metrics(&self, template: &mut String, gpus: &[GpuMetrics]) {
        let families: [CoreFamily; 4] = [
            ("all_smi_neuron_device_info", "bdf", |c| c.bdf.clone()),
            ("all_smi_neuron_serial_info", "serial_number", |c| {
                c.serial.clone()
            }),
            ("all_smi_neuron_arch_info", "architecture", |_| {
                ARCHITECTURE.to_string()
            }),
            ("all_smi_neuron_instance_info", "instance_type", |_| {
                INSTANCE_TYPE.to_string()
            }),
        ];
        for (name, label, value) in families {
            Self::push_header(template, name, "AWS Neuron device identity");
            for i in 0..gpus.len() {
                let labels = self.npu_labels(i, gpus);
                let v = value(&core(i, gpus));
                template.push_str(&format!("{name}{{{labels}, {label}=\"{v}\"}} 1\n"));
            }
        }
    }

    fn add_driver_metrics(&self, template: &mut String, gpus: &[GpuMetrics]) {
        Self::push_header(
            template,
            "all_smi_neuron_driver_info",
            "AWS Neuron kernel driver version",
        );
        for i in 0..gpus.len() {
            let labels = self.npu_labels(i, gpus);
            template.push_str(&format!(
                "all_smi_neuron_driver_info{{{labels}, version=\"{DRIVER_VERSION}\"}} 1\n"
            ));
        }
    }

    /// `all_smi_neuron_*` topology series, mirroring the real exporter:
    /// one row per NeuronCore, keyed by the *global flat* core index.
    fn add_topology_metrics(&self, template: &mut String, gpus: &[GpuMetrics]) {
        let gauges: [CoreFamily; 4] = [
            (
                "all_smi_neuron_device_index",
                "Driver enumeration index of the Neuron device",
                |c| c.device.to_string(),
            ),
            (
                "all_smi_neuron_core_index",
                "Global flat NeuronCore index",
                |c| c.flat.to_string(),
            ),
            (
                "all_smi_neuron_core_count",
                "NeuronCores on the parent Neuron device",
                |_| NEURONCORES_PER_DEVICE.to_string(),
            ),
            (
                "all_smi_neuron_device_memory_bytes",
                "HBM on the parent Neuron device in bytes",
                |_| DEVICE_MEMORY_BYTES.to_string(),
            ),
        ];

        for (metric_name, help_text, value) in gauges {
            Self::push_header(template, metric_name, help_text);
            for i in 0..gpus.len() {
                let labels = self.npu_labels(i, gpus);
                let v = value(&core(i, gpus));
                template.push_str(&format!("{metric_name}{{{labels}}} {v}\n"));
            }
        }
    }

    fn gpu_labels(&self, index: usize, gpus: &[GpuMetrics]) -> String {
        format!(
            "gpu=\"{}\", instance=\"{}\", gpu_uuid=\"{}\", gpu_index=\"{index}\"",
            self.gpu_name,
            self.instance_name,
            core(index, gpus).uuid
        )
    }

    fn npu_labels(&self, index: usize, gpus: &[GpuMetrics]) -> String {
        format!(
            "npu=\"{}\", instance=\"{}\", npu_uuid=\"{}\", npu_index=\"{index}\"",
            self.gpu_name,
            self.instance_name,
            core(index, gpus).uuid
        )
    }

    pub fn render_neuron_response(&self, template: &str, gpus: &[GpuMetrics]) -> String {
        let mut response = template.to_string();
        for (i, gpu) in gpus.iter().enumerate() {
            let util = (f64::from(gpu.utilization.clamp(0.0, 100.0)) * 100.0).round() / 100.0;
            // The mock node sizes its memory from the device name, so keep
            // its usage fraction and apply it to the NeuronCore's share.
            let fraction = if gpu.memory_total_bytes == 0 {
                0.0
            } else {
                (gpu.memory_used_bytes as f64 / gpu.memory_total_bytes as f64).clamp(0.0, 1.0)
            };
            let used = (NEURONCORE_MEMORY_BYTES as f64 * fraction) as u64;
            response = response
                .replace(&format!("{{{{NEURON_UTIL_{i}}}}}"), &format!("{util}"))
                .replace(&format!("{{{{NEURON_MEM_USED_{i}}}}}"), &used.to_string());
        }
        super::common::render_system_metrics(response)
    }
}

impl MockGenerator for NeuronMockGenerator {
    fn generate(&self, config: &MockConfig) -> MockResult<MockData> {
        self.validate_config(config)?;
        let gpus =
            super::common::generate_gpu_metrics(config.device_count, NEURONCORE_MEMORY_BYTES);
        let template = self.build_neuron_template(&gpus);
        let response = self.render_neuron_response(&template, &gpus);

        Ok(MockData {
            response,
            content_type: "text/plain; version=0.0.4".to_string(),
            timestamp: chrono::Utc::now(),
            platform: MockPlatform::Custom("AWS Neuron".to_string()),
        })
    }

    fn generate_template(&self, config: &MockConfig) -> MockResult<String> {
        self.validate_config(config)?;
        let gpus =
            super::common::generate_empty_gpu_metrics(config.device_count, NEURONCORE_MEMORY_BYTES);
        Ok(self.build_neuron_template(&gpus))
    }

    fn render(&self, template: &str, _config: &MockConfig) -> MockResult<String> {
        Ok(template.to_string())
    }

    fn platform(&self) -> MockPlatform {
        MockPlatform::Custom("AWS Neuron".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::metrics::PlatformType;
    use crate::mock::node::MockNode;

    fn generator() -> NeuronMockGenerator {
        NeuronMockGenerator::new(None, "node-0001".to_string())
    }

    fn served() -> String {
        let mut node = MockNode::new(
            "node-0001".to_string(),
            DEFAULT_NEURON_NAME.to_string(),
            PlatformType::Neuron,
        );
        node.update();
        node.get_response().to_string()
    }

    fn row<'a>(out: &'a str, family: &str, index: usize) -> &'a str {
        let prefix = format!("{family}{{");
        out.lines()
            .find(|l| {
                l.starts_with(&prefix)
                    && (l.contains(&format!("gpu_index=\"{index}\""))
                        || l.contains(&format!("npu_index=\"{index}\"")))
            })
            .unwrap_or_else(|| panic!("missing {family} for {index}"))
    }

    fn label<'a>(line: &'a str, key: &str) -> &'a str {
        line.split(&format!(" {key}=\""))
            .nth(1)
            .and_then(|s| s.split('"').next())
            .unwrap_or_else(|| panic!("no {key} in {line}"))
    }

    fn value(line: &str) -> f64 {
        line.rsplit(' ').next().unwrap().parse().unwrap()
    }

    #[test]
    fn template_numbers_cores_globally_and_groups_them_by_device() {
        let gpus = super::super::common::generate_empty_gpu_metrics(4, NEURONCORE_MEMORY_BYTES);
        let template = generator().build_neuron_template(&gpus);

        // 4 NeuronCores == 2 Trainium devices of 2 cores each.
        assert_eq!(value(row(&template, "all_smi_neuron_core_index", 3)), 3.0);
        assert_eq!(value(row(&template, "all_smi_neuron_device_index", 2)), 1.0);
        assert_eq!(
            value(row(&template, "all_smi_neuron_device_memory_bytes", 0)),
            34_359_738_368.0
        );
    }

    #[test]
    fn neuron_mock_emits_the_real_exporter_series() {
        let out = served();
        assert!(!out.contains("{{"), "unfilled placeholder:\n{out}");
        for name in [
            "all_smi_gpu_utilization{",
            "all_smi_gpu_memory_used_bytes{",
            "all_smi_gpu_memory_total_bytes{",
            "all_smi_ane_utilization{",
            "all_smi_gpu_info{",
            "all_smi_neuron_device_info{",
            "all_smi_neuron_serial_info{",
            "all_smi_neuron_arch_info{",
            "all_smi_neuron_instance_info{",
            "all_smi_neuron_driver_info{",
            "all_smi_neuron_device_index{",
            "all_smi_neuron_core_index{",
            "all_smi_neuron_core_count{",
            "all_smi_neuron_device_memory_bytes{",
        ] {
            assert!(out.contains(name), "missing {name}");
        }
        // Trainium exposes no temperature, power or clock reading.
        for name in [
            "all_smi_gpu_temperature_celsius",
            "all_smi_gpu_power_consumption_watts",
            "all_smi_gpu_frequency_mhz",
            "all_smi_ane_power_watts",
            "power_utilization_raw",
        ] {
            assert!(!out.contains(name), "unexpected {name}");
        }
        let info = row(&out, "all_smi_gpu_info", 0);
        assert!(info.contains("type=\"NPU\""));
        assert!(info.contains("utilization_source=\"neuron-monitor\""));
        assert!(info.contains("device_name=\"Trainium1\""));
        let keys: Vec<&str> = info
            .split(", ")
            .filter_map(|pair| pair.split_once('=').map(|(k, _)| k))
            .skip_while(|k| *k != "type")
            .skip(1)
            .collect();
        let mut sorted = keys.clone();
        sorted.sort_unstable();
        assert_eq!(keys, sorted, "{info}");
        assert_eq!(keys.len(), 20, "{info}");
    }

    /// Identity follows the reader: the uuid embeds the device serial and
    /// the flat core index, both cores of a device share serial, BDF and
    /// device index, and the per-core totals add up to the device HBM.
    #[test]
    fn neuron_mock_keeps_the_reader_invariants() {
        let out = served();
        let rows = crate::mock::constants::NUM_GPUS;
        for i in 0..rows {
            let info = row(&out, "all_smi_gpu_info", i);
            let serial = label(info, "serial_number");
            assert_eq!(serial.len(), 16);
            assert_eq!(label(info, "gpu_uuid"), format!("neuron-{serial}-nc{i}"));
            assert_eq!(
                label(row(&out, "all_smi_neuron_serial_info", i), "serial_number"),
                serial
            );
            assert_eq!(
                label(row(&out, "all_smi_neuron_device_info", i), "bdf"),
                label(info, "pci_bdf")
            );
            let used = value(row(&out, "all_smi_gpu_memory_used_bytes", i));
            let total = value(row(&out, "all_smi_gpu_memory_total_bytes", i));
            assert!(used <= total);
            let util = value(row(&out, "all_smi_gpu_utilization", i));
            assert!((0.0..=100.0).contains(&util));
        }
        for device in 0..rows / NEURONCORES_PER_DEVICE {
            let a = row(&out, "all_smi_gpu_info", device * 2);
            let b = row(&out, "all_smi_gpu_info", device * 2 + 1);
            for key in ["serial_number", "pci_bdf", "neuron_device_index"] {
                assert_eq!(label(a, key), label(b, key), "{key}");
            }
            let sum = value(row(&out, "all_smi_gpu_memory_total_bytes", device * 2))
                + value(row(&out, "all_smi_gpu_memory_total_bytes", device * 2 + 1));
            assert_eq!(
                sum,
                value(row(&out, "all_smi_neuron_device_memory_bytes", device * 2))
            );
        }
        assert_ne!(
            label(row(&out, "all_smi_gpu_info", 0), "serial_number"),
            label(row(&out, "all_smi_gpu_info", 2), "serial_number")
        );
    }
}
