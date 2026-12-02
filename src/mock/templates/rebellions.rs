//! Rebellions NPU mock template generator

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

use crate::mock::constants::DEFAULT_REBELLIONS_NAME;
use crate::mock::metrics::GpuMetrics;
use all_smi::traits::mock_generator::{
    MockConfig, MockData, MockGenerator, MockPlatform, MockResult,
};
use rand::{RngExt, rng};

/// HBM of one RBLN-CA22, as `rbln-stat` reports `memory.total` (15.72 GiB).
const ATOM_PLUS_MEMORY_BYTES: u64 = 16_877_879_296;
/// Firmware and KMD version of the captured 8x ATOM Plus node.
const FIRMWARE_VERSION: &str = "3.0.0";
const KMD_VERSION: &str = "3.0.0";
/// `board_info` and `location` every card of the capture reports.
const BOARD_INFO: &str = "0005000c";
const LOCATION: &str = "5";
const PCI_LINK_SPEED: &str = "32.0GT/s";
const PCI_LINK_WIDTH: &str = "16";
const STATUS: &str = "normal";
/// Performance states of the capture: idle cards sit in P14, the card
/// running a workload reads P2.
const PSTATE_IDLE: &str = "P14";
const PSTATE_ACTIVE: &str = "P2";

/// `(sid, pci bus, numa node)` of `rbln0` .. `rbln7` on the node captured in
/// `tests/fixtures/rbln-stat-loaded.json`.
const CAPTURED_CARDS: [(&str, u8, &str); 8] = [
    ("0000000022513364", 0x03, "0"),
    ("0000000022513363", 0x04, "0"),
    ("0000000022513360", 0x63, "0"),
    ("0000000022513361", 0x64, "0"),
    ("0000000022513413", 0x83, "1"),
    ("0000000022513415", 0x84, "1"),
    ("0000000022513305", 0xe3, "1"),
    ("0000000022513304", 0xe4, "1"),
];

/// `(metric, help, extra labels of card i)` for one vendor family.
type VendorFamily = (&'static str, &'static str, Box<dyn Fn(usize) -> String>);

/// Static identity of one card, as the reader caches it.
struct Card {
    sid: String,
    bus_id: String,
    numa_node: &'static str,
}

fn card(i: usize) -> Card {
    match CAPTURED_CARDS.get(i) {
        Some((sid, bus, numa)) => Card {
            sid: (*sid).to_string(),
            bus_id: format!("0000:{bus:02x}:00.0"),
            numa_node: numa,
        },
        // Beyond the captured eight: same shapes, fresh values.
        None => Card {
            sid: format!("{:016}", 22_513_500 + i),
            bus_id: format!("0000:{:02x}:00.0", 0x10 + i),
            numa_node: "0",
        },
    }
}

/// `rbln-stat` prints lowercase uuids.
fn uuid(gpu: &GpuMetrics) -> String {
    gpu.uuid.to_ascii_lowercase()
}

/// Rebellions NPU mock generator.
///
/// The exposition mirrors what a real 8x RBLN-CA22 (ATOM Plus) host serves
/// from `src/api/metrics/gpu.rs` plus `src/api/metrics/npu/rebellions.rs`
/// with the `rbln-stat` reader behind them: the generic `all_smi_gpu_*`
/// series with the host as `instance` and no frequency series (the reader
/// has no clock source), `all_smi_ane_utilization` at 0, `all_smi_gpu_info`
/// carrying the reader's Title Case detail keys, and the
/// `all_smi_rebellions_*` family. ATOM Plus has one die per card, so no
/// `all_smi_gpu_card_power_watts` series appears.
///
/// The `performance_state` and `status` labels on `all_smi_gpu_info` match
/// `all_smi_rebellions_pstate_info` and `all_smi_rebellions_status`, and the
/// idle and busy readings follow the capture: an idle card draws about
/// 17.5 to 18.7 W at 29 to 33 C in P14, a busy one reads P2 and runs hotter.
pub struct RebellionsMockGenerator {
    gpu_name: String,
    instance_name: String,
}

/// One card's readings for a single render.
struct Reading {
    utilization: f64,
    memory_used: u64,
    temperature: u32,
    power_watts: f64,
    pstate: &'static str,
}

impl Reading {
    fn sample(gpu: &GpuMetrics, rng: &mut impl RngExt) -> Self {
        // `rbln-stat` reports utilization with one decimal.
        let utilization = (f64::from(gpu.utilization.clamp(0.0, 100.0)) * 10.0).round() / 10.0;
        let fraction = if gpu.memory_total_bytes == 0 {
            0.0
        } else {
            gpu.memory_used_bytes as f64 / gpu.memory_total_bytes as f64
        };
        let memory_used = (ATOM_PLUS_MEMORY_BYTES as f64 * fraction.clamp(0.0, 1.0)) as u64;
        let (temperature, microwatts, pstate) = if utilization > 0.0 {
            (
                42.0 + utilization * 0.2 + rng.random_range(0.0..2.0),
                (35.0 + utilization * 0.5 + rng.random_range(0.0..2.0)) * 1e6,
                PSTATE_ACTIVE,
            )
        } else {
            (
                rng.random_range(29.0..34.0),
                rng.random_range(17.5..18.7) * 1e6,
                PSTATE_IDLE,
            )
        };
        Self {
            utilization,
            memory_used,
            temperature: temperature as u32,
            // `card_power` is an integer microwatt count.
            power_watts: microwatts.round() / 1e6,
            pstate,
        }
    }
}

impl RebellionsMockGenerator {
    pub fn new(gpu_name: Option<String>, instance_name: String) -> Self {
        Self {
            gpu_name: gpu_name.unwrap_or_else(|| DEFAULT_REBELLIONS_NAME.to_string()),
            instance_name,
        }
    }

    pub fn build_rebellions_template(&self, gpus: &[GpuMetrics]) -> String {
        let mut template = String::with_capacity(16 * 1024);

        self.add_gpu_metrics(&mut template, gpus);
        self.add_ane_utilization(&mut template, gpus);
        self.add_gpu_info_metric(&mut template, gpus);
        self.add_vendor_metrics(&mut template, gpus);

        super::common::add_system_metrics(&mut template, &self.instance_name);

        template
    }

    fn gpu_labels(&self, i: usize, gpu: &GpuMetrics) -> String {
        format!(
            "gpu=\"{}\", instance=\"{}\", gpu_uuid=\"{}\", gpu_index=\"{i}\"",
            self.gpu_name,
            self.instance_name,
            uuid(gpu)
        )
    }

    fn npu_labels(&self, i: usize, gpu: &GpuMetrics) -> String {
        format!(
            "npu=\"{}\", instance=\"{}\", npu_uuid=\"{}\", npu_index=\"{i}\"",
            self.gpu_name,
            self.instance_name,
            uuid(gpu)
        )
    }

    fn push_header(template: &mut String, name: &str, help: &str) {
        template.push_str(&format!("# HELP {name} {help}\n# TYPE {name} gauge\n"));
    }

    fn add_gpu_metrics(&self, template: &mut String, gpus: &[GpuMetrics]) {
        let families = [
            (
                "all_smi_gpu_utilization",
                "GPU utilization percentage (omitted when the device reports no utilization)",
                "RB_UTIL",
            ),
            (
                "all_smi_gpu_memory_used_bytes",
                "GPU memory used in bytes",
                "RB_MEM_USED",
            ),
            (
                "all_smi_gpu_memory_total_bytes",
                "GPU memory total in bytes",
                "",
            ),
            (
                "all_smi_gpu_temperature_celsius",
                "GPU temperature in celsius (omitted when no sensor reports one)",
                "RB_TEMP",
            ),
            (
                "all_smi_gpu_power_consumption_watts",
                "GPU power consumption in watts (omitted when the device reports no power)",
                "RB_POWER",
            ),
        ];
        for (name, help, key) in families {
            Self::push_header(template, name, help);
            for (i, gpu) in gpus.iter().enumerate() {
                let labels = self.gpu_labels(i, gpu);
                let value = if key.is_empty() {
                    ATOM_PLUS_MEMORY_BYTES.to_string()
                } else {
                    format!("{{{{{key}_{i}}}}}")
                };
                template.push_str(&format!("{name}{{{labels}}} {value}\n"));
            }
        }
    }

    fn add_ane_utilization(&self, template: &mut String, gpus: &[GpuMetrics]) {
        Self::push_header(
            template,
            "all_smi_ane_utilization",
            "ANE utilization in mW (omitted when the native metrics source is unavailable)",
        );
        for (i, gpu) in gpus.iter().enumerate() {
            let labels = self.gpu_labels(i, gpu);
            template.push_str(&format!("all_smi_ane_utilization{{{labels}}} 0\n"));
        }
    }

    /// `all_smi_gpu_info` with `type="NPU"` and the detail keys the
    /// `rbln-stat` reader writes, sanitized and sorted as the exporter does.
    fn add_gpu_info_metric(&self, template: &mut String, gpus: &[GpuMetrics]) {
        Self::push_header(template, "all_smi_gpu_info", "GPU/NPU device information");
        for (i, gpu) in gpus.iter().enumerate() {
            let base = self.gpu_labels(i, gpu);
            let detail = device_detail(i)
                .iter()
                .map(|(k, v)| format!("{k}=\"{v}\""))
                .collect::<Vec<_>>()
                .join(", ");
            template.push_str(&format!(
                "all_smi_gpu_info{{{base}, type=\"NPU\", {detail}}} 1\n"
            ));
        }
    }

    fn add_vendor_metrics(&self, template: &mut String, gpus: &[GpuMetrics]) {
        let model = model_label(&self.gpu_name);
        let families: [VendorFamily; 5] = [
            (
                "all_smi_rebellions_firmware_info",
                "Rebellions NPU firmware version",
                Box::new(|_| format!("firmware=\"{FIRMWARE_VERSION}\"")),
            ),
            (
                "all_smi_rebellions_kmd_info",
                "Rebellions KMD version",
                Box::new(|_| format!("version=\"{KMD_VERSION}\"")),
            ),
            (
                "all_smi_rebellions_device_info",
                "Rebellions device information",
                Box::new(move |i| {
                    format!(
                        "model=\"{model}\", sid=\"{}\", location=\"{LOCATION}\"",
                        card(i).sid
                    )
                }),
            ),
            (
                "all_smi_rebellions_pstate_info",
                "Current performance state",
                Box::new(|i| format!("pstate=\"{{{{RB_PSTATE_{i}}}}}\"")),
            ),
            (
                "all_smi_rebellions_status",
                "Device operational status",
                Box::new(|_| format!("status=\"{STATUS}\"")),
            ),
        ];
        for (name, help, extra) in families {
            Self::push_header(template, name, help);
            for (i, gpu) in gpus.iter().enumerate() {
                let labels = self.npu_labels(i, gpu);
                template.push_str(&format!("{name}{{{labels}, {}}} 1\n", extra(i)));
            }
        }
    }

    pub fn render_rebellions_response(&self, template: &str, gpus: &[GpuMetrics]) -> String {
        let mut response = template.to_string();
        let mut rng = rng();

        for (i, gpu) in gpus.iter().enumerate() {
            let r = Reading::sample(gpu, &mut rng);
            let values = [
                ("RB_UTIL", format!("{}", r.utilization)),
                ("RB_MEM_USED", r.memory_used.to_string()),
                ("RB_TEMP", r.temperature.to_string()),
                ("RB_POWER", format!("{}", r.power_watts)),
                ("RB_PSTATE", r.pstate.to_string()),
            ];
            for (key, value) in values {
                response = response.replace(&format!("{{{{{key}_{i}}}}}"), &value);
            }
        }

        super::common::render_system_metrics(response)
    }
}

/// The `model` label the exporter derives from the SKU.
fn model_label(name: &str) -> &'static str {
    let name = name.trim().to_ascii_uppercase();
    if name.starts_with("RBLN-CR") || name.contains("REBEL100") {
        if name == "RBLN-CR13" || name.contains("REBEL100") {
            "REBEL100"
        } else {
            "REBEL"
        }
    } else if name == "RBLN-CA25" || name.contains("ATOM MAX") {
        "ATOM-Max"
    } else if name == "RBLN-CA22" || name.contains("ATOM+") {
        "ATOM-Plus"
    } else {
        "ATOM"
    }
}

/// The reader's detail keys for one card, as `sanitize_label_name` spells
/// them, in label-name order. `performance_state` moves with the load.
fn device_detail(i: usize) -> Vec<(&'static str, String)> {
    let card = card(i);
    vec![
        ("board_info", BOARD_INFO.to_string()),
        ("device_path", format!("rbln{i}")),
        ("firmware_version", FIRMWARE_VERSION.to_string()),
        ("kmd_version", KMD_VERSION.to_string()),
        ("lib_name", "RBLN-SDK".to_string()),
        ("lib_version", KMD_VERSION.to_string()),
        ("location", LOCATION.to_string()),
        ("pci_bus_id", card.bus_id),
        ("pci_link_speed", PCI_LINK_SPEED.to_string()),
        ("pci_numa_node", card.numa_node.to_string()),
        ("pcie_link_width", PCI_LINK_WIDTH.to_string()),
        ("performance_state", format!("{{{{RB_PSTATE_{i}}}}}")),
        ("serial_id", card.sid),
        ("status", STATUS.to_string()),
    ]
}

impl MockGenerator for RebellionsMockGenerator {
    fn generate(&self, config: &MockConfig) -> MockResult<MockData> {
        self.validate_config(config)?;

        let gpus = super::common::generate_gpu_metrics(config.device_count, ATOM_PLUS_MEMORY_BYTES);
        let template = self.build_rebellions_template(&gpus);
        let response = self.render_rebellions_response(&template, &gpus);

        Ok(MockData {
            response,
            content_type: "text/plain; version=0.0.4".to_string(),
            timestamp: chrono::Utc::now(),
            platform: MockPlatform::Custom("Rebellions".to_string()),
        })
    }

    fn generate_template(&self, config: &MockConfig) -> MockResult<String> {
        self.validate_config(config)?;
        let gpus =
            super::common::generate_empty_gpu_metrics(config.device_count, ATOM_PLUS_MEMORY_BYTES);
        Ok(self.build_rebellions_template(&gpus))
    }

    fn render(&self, template: &str, _config: &MockConfig) -> MockResult<String> {
        Ok(template.to_string())
    }

    fn platform(&self) -> MockPlatform {
        MockPlatform::Custom("Rebellions".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::metrics::PlatformType;
    use crate::mock::node::MockNode;

    fn served() -> String {
        let mut node = MockNode::new(
            "node-0001".to_string(),
            DEFAULT_REBELLIONS_NAME.to_string(),
            PlatformType::Rebellions,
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

    #[test]
    fn rebellions_mock_emits_the_real_exporter_series() {
        let out = served();
        assert!(!out.contains("{{"), "unfilled placeholder:\n{out}");
        for name in [
            "all_smi_gpu_utilization{",
            "all_smi_gpu_memory_used_bytes{",
            "all_smi_gpu_memory_total_bytes{",
            "all_smi_gpu_temperature_celsius{",
            "all_smi_gpu_power_consumption_watts{",
            "all_smi_ane_utilization{",
            "all_smi_gpu_info{",
            "all_smi_rebellions_firmware_info{",
            "all_smi_rebellions_kmd_info{",
            "all_smi_rebellions_device_info{",
            "all_smi_rebellions_pstate_info{",
            "all_smi_rebellions_status{",
        ] {
            assert!(out.contains(name), "missing {name}");
        }
        for name in [
            "all_smi_gpu_frequency_mhz",
            "all_smi_gpu_card_power_watts",
            "all_smi_npu_",
            "all_smi_rebellions_driver_version",
            "all_smi_ane_power_watts",
        ] {
            assert!(!out.contains(name), "unexpected {name}");
        }
        assert!(out.contains("gpu=\"RBLN-CA22\", instance=\"node-0001\""));
        assert!(out.contains("model=\"ATOM-Plus\""));
        assert!(out.contains(&format!(
            "all_smi_gpu_memory_total_bytes{{gpu=\"RBLN-CA22\", instance=\"node-0001\", gpu_uuid=\""
        )));
        assert!(out.lines().any(
            |l| l.starts_with("all_smi_gpu_memory_total_bytes{") && l.ends_with(" 16877879296")
        ));
    }

    #[test]
    fn rebellions_mock_gpu_info_labels_match_the_reader() {
        let out = served();
        let info = row(&out, "all_smi_gpu_info", 0);
        let keys: Vec<&str> = info
            .split(", ")
            .filter_map(|pair| pair.split_once('=').map(|(k, _)| k))
            .skip_while(|k| *k != "type")
            .skip(1)
            .collect();
        assert_eq!(
            keys,
            [
                "board_info",
                "device_path",
                "firmware_version",
                "kmd_version",
                "lib_name",
                "lib_version",
                "location",
                "pci_bus_id",
                "pci_link_speed",
                "pci_numa_node",
                "pcie_link_width",
                "performance_state",
                "serial_id",
                "status",
            ]
        );
        assert!(info.contains("type=\"NPU\""));
        assert!(info.contains("serial_id=\"0000000022513364\""));
    }

    /// Identity and state agree across the series that repeat them, and
    /// the readings stay in the captured idle or busy envelope.
    #[test]
    fn rebellions_mock_keeps_the_reader_invariants() {
        assert_invariants(&served(), crate::mock::constants::NUM_GPUS);

        // Idle cards (utilization 0) take the captured idle envelope.
        let gpus = super::super::common::generate_empty_gpu_metrics(2, ATOM_PLUS_MEMORY_BYTES);
        let generator = RebellionsMockGenerator::new(None, "node-0001".to_string());
        let template = generator.build_rebellions_template(&gpus);
        let idle = generator.render_rebellions_response(&template, &gpus);
        assert!(!idle.contains("{{"), "unfilled placeholder:\n{idle}");
        assert!(idle.contains("pstate=\"P14\""));
        assert_invariants(&idle, 2);
    }

    fn assert_invariants(out: &str, devices: usize) {
        for i in 0..devices {
            let info = row(out, "all_smi_gpu_info", i);
            let pstate = label(row(out, "all_smi_rebellions_pstate_info", i), "pstate");
            assert_eq!(label(info, "performance_state"), pstate);
            assert_eq!(
                label(info, "status"),
                label(row(out, "all_smi_rebellions_status", i), "status")
            );
            assert_eq!(label(info, "kmd_version"), label(info, "lib_version"));
            assert_eq!(
                label(info, "serial_id"),
                label(row(out, "all_smi_rebellions_device_info", i), "sid")
            );

            let value = |family: &str| -> f64 {
                row(out, family, i)
                    .rsplit(' ')
                    .next()
                    .unwrap()
                    .parse()
                    .unwrap()
            };
            let util = value("all_smi_gpu_utilization");
            let power = value("all_smi_gpu_power_consumption_watts");
            let temp = value("all_smi_gpu_temperature_celsius");
            if util > 0.0 {
                assert_eq!(pstate, PSTATE_ACTIVE);
                assert!(power > 30.0, "busy card at {power} W");
            } else {
                assert_eq!(pstate, PSTATE_IDLE);
                assert!((17.0..19.0).contains(&power), "idle card at {power} W");
                assert!((29.0..34.0).contains(&temp), "idle card at {temp} C");
            }
            assert!(value("all_smi_gpu_memory_used_bytes") <= ATOM_PLUS_MEMORY_BYTES as f64);
        }
    }
}
