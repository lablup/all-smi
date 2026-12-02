//! Intel client GPU mock template generator (issue #244).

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
    HostMemory, LINUX_INTEL_CPU, add_cpu_metrics, add_memory_metrics, render_cpu_metrics,
    render_memory_metrics,
};
use crate::mock::metrics::{CpuMetrics, GpuMetrics, MemoryMetrics, PlatformType};
use all_smi::traits::mock_generator::{
    MockConfig, MockData, MockGenerator, MockPlatform, MockResult,
};
use rand::{RngExt, rng};

/// Engine classes the sysfs engine reader reports for a card, in the order
/// it lays them out (render, compute, then the rest alphabetically).
const DISCRETE_ENGINES: [&str; 5] = ["render", "compute", "copy", "video", "video-enhance"];
/// Pre-Meteor Lake integrated parts have no compute (CCS) engine.
const INTEGRATED_ENGINES: [&str; 4] = ["render", "copy", "video", "video-enhance"];

/// Power envelope of a discrete Arc card. The 225 W ceiling is the A770's
/// board power; the idle draw is a modelling choice.
const DISCRETE_IDLE_WATTS: f64 = 35.0;
const DISCRETE_MAX_WATTS: f64 = 225.0;
/// Graphics clock range. The 2400 MHz discrete ceiling is the A770 boost
/// clock; the integrated ceiling and the idle floor are modelling choices.
const DISCRETE_MAX_MHZ: f64 = 2400.0;
const INTEGRATED_MAX_MHZ: f64 = 1500.0;
const IDLE_MHZ: f64 = 300.0;

/// Intel client GPU mock generator.
///
/// The exposition mirrors what a real Linux host serves from `all-smi api`
/// through the sysfs reader (`src/device/readers/intel_gpu_linux.rs`)
/// without a Level Zero runtime: the generic GPU series with the host as
/// `instance` and `Intel-GPU-<pci bdf>` as uuid, `all_smi_ane_utilization`
/// at 0, `all_smi_gpu_info` carrying the reader's Title Case detail keys
/// (`Device ID`, `Variant`, `Driver`, `Architecture`, `Source: *`, ...),
/// and one `all_smi_gpu_engine_utilization` row per engine class. The card
/// utilization is the busier of the render and compute engines, as the
/// reader derives it. CPU, memory and chassis follow the Linux readers.
pub struct IntelGpuMockGenerator {
    gpu_name: String,
    instance_name: String,
}

/// Static identity the reader writes for one card.
struct IntelIdentity {
    device_id: u32,
    driver: &'static str,
    architecture: &'static str,
    sycl_capable: &'static str,
    integrated: bool,
}

impl IntelIdentity {
    fn for_name(name: &str) -> Self {
        let lower = name.to_lowercase();
        let integrated = is_integrated_name(name);
        let (architecture, sycl_capable) = architecture_of(&lower);
        let battlemage = architecture.starts_with("Battlemage");
        // PCI device IDs from the reader's marketing-name table
        // (`intel_gpu_names.rs`), picked to resolve back to `name`'s family.
        let device_id = if lower.contains("a750") {
            0x56A2
        } else if lower.contains("a580") {
            0x56A3
        } else if lower.contains("a380") || lower.contains("a310") {
            0x56A5
        } else if battlemage {
            0xE20B
        } else if architecture.starts_with("Xe-LPG (") {
            0x7D55
        } else if architecture.starts_with("Pre-Xe") {
            0x4C8A
        } else if integrated {
            0x9A49
        } else {
            0x56A0
        };
        Self {
            device_id,
            // Battlemage binds to `xe`; Alchemist and the integrated parts
            // to `i915`.
            driver: if battlemage { "xe" } else { "i915" },
            architecture,
            sycl_capable,
            integrated,
        }
    }

    fn pci_bus(&self, index: usize) -> String {
        if self.integrated {
            // The iGPU always sits at device 2 on the root bus.
            "0000:00:02.0".to_string()
        } else {
            format!("0000:{:02x}:00.0", 0x03 + index)
        }
    }

    /// Engine classes with a busy counter. The `xe` driver exposes none on
    /// a mainline kernel, so the reader falls back to GT idle residency and
    /// writes no `Engine:` rows. Which classes an i915 part has is a
    /// modelling choice: CCS on Alchemist and Meteor Lake, none before.
    fn engines(&self) -> &'static [&'static str] {
        if self.driver == "xe" {
            &[]
        } else if self.integrated && !self.architecture.starts_with("Xe-LPG") {
            &INTEGRATED_ENGINES
        } else {
            &DISCRETE_ENGINES
        }
    }

    /// `all_smi_gpu_info` detail labels: the reader's static keys,
    /// sanitized (`Source: Power` -> `source__power`) and sorted the way
    /// `GpuMetricExporter` sorts them. `Fan Speed` and the `Engine: *`
    /// entries are volatile and never appear here.
    fn detail_labels(&self, index: usize, total_memory: u64) -> String {
        let mut detail: Vec<(&str, String)> = vec![
            ("architecture", self.architecture.to_string()),
            ("device_id", format!("{:#06x}", self.device_id)),
            ("driver", self.driver.to_string()),
            ("metrics_source", "sysfs (engine counters)".to_string()),
            ("pci_bus", self.pci_bus(index)),
            // Modelling choice: no `fan1_input`, so no fan series. The
            // reader would report `hwmon` and a tachometer if one existed.
            ("source__fan", "unavailable".to_string()),
            ("source__frequency", "DRM sysfs".to_string()),
            (
                "source__utilization",
                if self.driver == "xe" {
                    "Xe GT idle residency"
                } else {
                    "DRM engine counters"
                }
                .to_string(),
            ),
            ("sycl_capable", self.sycl_capable.to_string()),
            (
                "variant",
                if self.integrated {
                    "Integrated"
                } else {
                    "Discrete"
                }
                .to_string(),
            ),
        ];
        if self.integrated {
            detail.push((
                "memory",
                "Shared system memory (no dedicated VRAM)".to_string(),
            ));
            detail.push((
                "source__memory",
                "unavailable/shared system memory".to_string(),
            ));
            detail.push(("source__power", "unavailable".to_string()));
            detail.push(("source__temperature", "unavailable".to_string()));
        } else {
            detail.push(("source__memory", "DRM sysfs".to_string()));
            detail.push((
                "source__power",
                if self.driver == "xe" {
                    "energy delta (xe)"
                } else {
                    "hwmon"
                }
                .to_string(),
            ));
            detail.push(("source__temperature", "hwmon".to_string()));
            detail.push(("vram_total", format!("{total_memory} bytes")));
        }
        detail.sort();
        detail
            .iter()
            .map(|(k, v)| format!("{k}=\"{v}\""))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Architecture label and SYCL capability, mirroring
/// `classify_intel_architecture` for the names this mock supports. A test
/// checks the two agree on Linux, where the real classifier is compiled.
fn architecture_of(lower: &str) -> (&'static str, &'static str) {
    if (lower.contains("hd graphics") || lower.contains("uhd graphics"))
        && !lower.contains("iris")
        && !lower.contains("arc")
        && !lower.contains("xe")
    {
        ("Pre-Xe (HD/UHD Graphics)", "No")
    } else if lower.contains("battlemage")
        || (lower.contains("arc")
            && (lower.contains("b580") || lower.contains("b570") || lower.contains("b380")))
    {
        ("Battlemage (Xe2, B-series)", "Yes")
    } else if lower.contains("arc")
        && (lower.contains("a3") || lower.contains("a5") || lower.contains("a7"))
    {
        ("Alchemist (Xe-HPG, A-series)", "Yes")
    } else if lower.contains("arc") && lower.contains("graphics") {
        ("Xe-LPG (Meteor Lake)", "Yes")
    } else if lower.contains("iris") && lower.contains("xe") {
        ("Iris Xe (Tiger/Alder/Raptor Lake)", "Yes")
    } else {
        ("Unknown", "Unknown")
    }
}

/// Dedicated memory of the card `name` names, in bytes. Integrated GPUs
/// report `0`, as the reader does for parts without VRAM.
pub fn intel_gpu_memory_bytes(name: &str) -> u64 {
    if is_integrated_name(name) {
        return 0;
    }
    const GB: u64 = 1024 * 1024 * 1024;
    let lower = name.to_lowercase();
    if name.contains("16GB") {
        16 * GB
    } else if name.contains("12GB") {
        12 * GB
    } else if name.contains("10GB") {
        10 * GB
    } else if name.contains("8GB") {
        8 * GB
    } else if name.contains("6GB") {
        6 * GB
    } else if name.contains("4GB") {
        4 * GB
    } else if lower.contains("a770") {
        16 * GB
    } else if lower.contains("a750") || lower.contains("a580") {
        8 * GB
    } else if lower.contains("a380") {
        6 * GB
    } else if lower.contains("b570") {
        10 * GB
    } else {
        // Arc B580, and the default for an unsized discrete name.
        12 * GB
    }
}

impl IntelGpuMockGenerator {
    /// Create a new Intel client GPU mock generator. Supported `--gpu-name`
    /// values are the names the sysfs reader resolves: discrete Arc
    /// (`Intel Arc A770`, `Intel Arc A750`, `Intel Arc B-series
    /// (Battlemage)`) and integrated families (`Intel Arc Graphics (Core
    /// Ultra / Meteor Lake)`, `Intel Iris Xe Graphics (Tiger Lake)`).
    /// Integrated names yield `0` total memory, as on the real reader.
    pub fn new(gpu_name: Option<String>, instance_name: String) -> Self {
        Self {
            gpu_name: gpu_name
                .unwrap_or_else(|| crate::mock::constants::DEFAULT_INTEL_GPU_NAME.to_string()),
            instance_name,
        }
    }

    fn get_gpu_memory_bytes(&self) -> u64 {
        intel_gpu_memory_bytes(&self.gpu_name)
    }

    fn gpu_labels(&self, identity: &IntelIdentity, index: usize) -> String {
        format!(
            "gpu=\"{}\", instance=\"{}\", gpu_uuid=\"Intel-GPU-{}\", gpu_index=\"{index}\"",
            self.gpu_name,
            self.instance_name,
            identity.pci_bus(index)
        )
    }

    /// Build the GPU, CPU and memory part of the exposition. Disk and
    /// chassis follow, in the real exporter order, through
    /// [`Self::add_chassis_metrics`] after the shared disk block.
    pub fn build_intel_template(
        &self,
        gpus: &[GpuMetrics],
        cpu: &CpuMetrics,
        memory: &MemoryMetrics,
    ) -> String {
        let mut template = String::with_capacity(8192);
        self.add_gpu_metrics(&mut template, gpus.len());
        // The fdinfo walk gives a real host process rows with `--processes`.
        if super::process::is_process_mock_enabled() {
            let identity = IntelIdentity::for_name(&self.gpu_name);
            let view = intel_gpu_view(&identity, self.get_gpu_memory_bytes(), gpus);
            super::process::add_live_process_template(&mut template, &view);
        }
        add_cpu_metrics(&mut template, &self.instance_name, cpu, LINUX_INTEL_CPU);
        add_memory_metrics(
            &mut template,
            &self.instance_name,
            &HostMemory::from_metrics(memory),
        );
        template
    }

    fn add_gpu_metrics(&self, template: &mut String, count: usize) {
        let identity = IntelIdentity::for_name(&self.gpu_name);
        let total = self.get_gpu_memory_bytes();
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
                "",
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
            // An integrated part has no hwmon temperature, so the exporter
            // omits the series (`temperature == 0` means "no reading").
            if identity.integrated && key == "TEMP" {
                continue;
            }
            push_family(template, name, help);
            for i in 0..count {
                let labels = self.gpu_labels(&identity, i);
                let value = if key.is_empty() {
                    total.to_string()
                } else {
                    format!("{{{{INTEL_{key}_{i}}}}}")
                };
                template.push_str(&format!("{name}{{{labels}}} {value}\n"));
            }
        }

        // Non-Apple readers report the ANE as 0, which the exporter keeps.
        push_family(
            template,
            "all_smi_ane_utilization",
            "ANE utilization in mW (omitted when the native metrics source is unavailable)",
        );
        for i in 0..count {
            let labels = self.gpu_labels(&identity, i);
            template.push_str(&format!("all_smi_ane_utilization{{{labels}}} 0\n"));
        }

        push_family(template, "all_smi_gpu_info", "GPU/NPU device information");
        for i in 0..count {
            let labels = self.gpu_labels(&identity, i);
            let detail = identity.detail_labels(i, total);
            template.push_str(&format!(
                "all_smi_gpu_info{{{labels}, type=\"GPU\", {detail}}} 1\n"
            ));
        }

        if identity.engines().is_empty() {
            return;
        }
        push_family(
            template,
            "all_smi_gpu_engine_utilization",
            "GPU engine utilization percentage, one row per engine class",
        );
        for i in 0..count {
            let labels = self.gpu_labels(&identity, i);
            for engine in identity.engines() {
                template.push_str(&format!(
                    "all_smi_gpu_engine_utilization{{{labels}, engine=\"{engine}\"}} {{{{INTEL_ENGINE_{engine}_{i}}}}}\n"
                ));
            }
        }
    }

    /// The generic Linux chassis reader's series: platform identity and,
    /// because it has no power source of its own, the summed GPU power the
    /// collection loop attaches.
    pub fn add_chassis_metrics(&self, template: &mut String) {
        let host = format!("hostname=\"{0}\", instance=\"{0}\"", self.instance_name);
        push_family(
            template,
            "all_smi_chassis_info",
            "Chassis/node identification information",
        );
        template.push_str(&format!(
            "all_smi_chassis_info{{{host}, platform=\"Linux\"}} 1\n"
        ));
        push_family(
            template,
            "all_smi_chassis_power_watts",
            "Total chassis power consumption in watts",
        );
        template.push_str(&format!(
            "all_smi_chassis_power_watts{{{host}}} {{{{INTEL_CHASSIS_POWER}}}}\n"
        ));
    }

    /// Render dynamic values for Intel GPUs into a previously built template.
    pub fn render_intel_response(
        &self,
        template: &str,
        gpus: &[GpuMetrics],
        cpu: &CpuMetrics,
        memory: &MemoryMetrics,
    ) -> String {
        // The renderer is constructed without the name, so the identity is
        // recovered from what the template carries.
        let name = template
            .lines()
            .find_map(|l| l.strip_prefix("all_smi_gpu_info{gpu=\""))
            .and_then(|rest| rest.split('"').next())
            .unwrap_or(&self.gpu_name)
            .to_string();
        let identity = IntelIdentity::for_name(&name);
        let total = intel_gpu_memory_bytes(&name);
        let mut rng = rng();
        let mut response = template.to_string();
        let mut chassis_power = 0.0;

        for (i, gpu) in gpus.iter().enumerate() {
            let util = (f64::from(gpu.utilization).clamp(0.0, 100.0) * 100.0).round() / 100.0;
            let load = util / 100.0;

            // Engine rows: render carries the card figure, compute never
            // exceeds it, so max(render, compute) is the card utilization
            // exactly as the reader picks it.
            for engine in identity.engines() {
                let pct = match *engine {
                    "render" => util,
                    "compute" => util * rng.random_range(0.2..1.0),
                    _ => util * rng.random_range(0.0..0.5),
                };
                response = response.replace(
                    &format!("{{{{INTEL_ENGINE_{engine}_{i}}}}}"),
                    &format!("{:.2}", (pct * 100.0).round() / 100.0),
                );
            }

            let used = scaled_used(gpu, total);
            let (power, max_mhz) = if identity.integrated {
                (0.0, INTEGRATED_MAX_MHZ)
            } else {
                (
                    DISCRETE_IDLE_WATTS + load * (DISCRETE_MAX_WATTS - DISCRETE_IDLE_WATTS),
                    DISCRETE_MAX_MHZ,
                )
            };
            let freq = (IDLE_MHZ + load * (max_mhz - IDLE_MHZ)).round() as u32;
            chassis_power += power;

            response = response
                .replace(&format!("{{{{INTEL_UTIL_{i}}}}}"), &format!("{util:.2}"))
                .replace(&format!("{{{{INTEL_MEM_USED_{i}}}}}"), &used.to_string())
                .replace(
                    &format!("{{{{INTEL_TEMP_{i}}}}}"),
                    &gpu.temperature_celsius.to_string(),
                )
                .replace(&format!("{{{{INTEL_POWER_{i}}}}}"), &format!("{power:.3}"))
                .replace(&format!("{{{{INTEL_FREQ_{i}}}}}"), &freq.to_string());
        }

        response = response.replace("{{INTEL_CHASSIS_POWER}}", &format!("{chassis_power:.2}"));
        if chassis_power <= 0.0 {
            // The collection loop attaches GPU power only when it is
            // positive; without it the chassis has no power series.
            response = strip_family(&response, "all_smi_chassis_power_watts");
        }
        response = super::process::render_process_response(
            response,
            &intel_gpu_view(&identity, total, gpus),
        );
        response = render_cpu_metrics(response, cpu, 0.0);
        render_memory_metrics(response, &HostMemory::from_metrics(memory))
    }
}

/// The generator's memory draw rescaled onto the card's real VRAM.
fn scaled_used(gpu: &GpuMetrics, total: u64) -> u64 {
    if gpu.memory_total_bytes > 0 && total > 0 {
        let ratio = (gpu.memory_used_bytes as f64 / gpu.memory_total_bytes as f64).clamp(0.0, 1.0);
        (total as f64 * ratio) as u64
    } else {
        0
    }
}

/// The GPUs as the reader names them (`Intel-GPU-<bdf>` uuids, VRAM-sized
/// memory), for the shared process template.
fn intel_gpu_view(identity: &IntelIdentity, total: u64, gpus: &[GpuMetrics]) -> Vec<GpuMetrics> {
    gpus.iter()
        .enumerate()
        .map(|(i, gpu)| GpuMetrics {
            uuid: format!("Intel-GPU-{}", identity.pci_bus(i)),
            memory_used_bytes: scaled_used(gpu, total),
            memory_total_bytes: total,
            ..gpu.clone()
        })
        .collect()
}

fn push_family(template: &mut String, name: &str, help: &str) {
    template.push_str(&format!("# HELP {name} {help}\n"));
    template.push_str(&format!("# TYPE {name} gauge\n"));
}

/// Drop every line of `family` (samples and its HELP/TYPE comments).
fn strip_family(text: &str, family: &str) -> String {
    let sample = format!("{family}{{");
    let help = format!("# HELP {family} ");
    let kind = format!("# TYPE {family} ");
    text.lines()
        .filter(|l| !(l.starts_with(&sample) || l.starts_with(&help) || l.starts_with(&kind)))
        .flat_map(|l| [l, "\n"])
        .collect()
}

/// Heuristic: a GPU name represents an integrated Intel GPU when it
/// lacks an Arc model number (A770 / B580 / etc.) AND contains one of
/// the integrated-family tokens. Matches the production reader's
/// classification so the mock and the real reader agree on `Variant`.
fn is_integrated_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    let has_arc_model = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|token| {
            let bytes = token.as_bytes();
            if bytes.len() < 4 {
                return false;
            }
            let first = bytes[0] as char;
            matches!(first, 'a' | 'b' | 'c' | 'd') && bytes[1..].iter().all(|b| b.is_ascii_digit())
        });
    if has_arc_model || lower.contains("b-series") || lower.contains("a-series") {
        return false;
    }
    lower.contains("iris")
        || lower.contains("uhd")
        || lower.contains("hd graphics")
        || lower.contains("xe graphics")
        || (lower.contains("arc") && lower.contains("graphics"))
        || lower.contains("intel graphics")
}

impl MockGenerator for IntelGpuMockGenerator {
    fn generate(&self, config: &MockConfig) -> MockResult<MockData> {
        self.validate_config(config)?;

        let platform = PlatformType::Intel;
        let mut gpus = crate::mock::generator::generate_gpus(&self.gpu_name, &platform);
        gpus.truncate(config.device_count);
        let cpu = crate::mock::generator::generate_cpu_metrics(&platform);
        let memory = crate::mock::generator::generate_memory_metrics();

        let mut template = self.build_intel_template(&gpus, &cpu, &memory);
        self.add_chassis_metrics(&mut template);
        let response = self.render_intel_response(&template, &gpus, &cpu, &memory);

        Ok(MockData {
            response,
            content_type: "text/plain; version=0.0.4".to_string(),
            timestamp: chrono::Utc::now(),
            platform: MockPlatform::IntelGpu,
        })
    }

    fn generate_template(&self, config: &MockConfig) -> MockResult<String> {
        self.validate_config(config)?;

        let platform = PlatformType::Intel;
        let mut gpus = crate::mock::generator::generate_gpus(&self.gpu_name, &platform);
        gpus.truncate(config.device_count);
        let cpu = crate::mock::generator::generate_cpu_metrics(&platform);
        let memory = crate::mock::generator::generate_memory_metrics();
        let mut template = self.build_intel_template(&gpus, &cpu, &memory);
        self.add_chassis_metrics(&mut template);
        Ok(template)
    }

    fn render(&self, template: &str, config: &MockConfig) -> MockResult<String> {
        self.validate_config(config)?;
        Ok(template.to_string())
    }

    fn platform(&self) -> MockPlatform {
        MockPlatform::IntelGpu
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::generator::{generate_cpu_metrics, generate_gpus, generate_memory_metrics};

    fn value(line: &str) -> f64 {
        line.rsplit(' ').next().unwrap().parse().unwrap()
    }

    fn rendered(name: &str) -> String {
        let platform = PlatformType::Intel;
        let gpus = generate_gpus(name, &platform);
        let cpu = generate_cpu_metrics(&platform);
        let memory = generate_memory_metrics();
        let generator = IntelGpuMockGenerator::new(Some(name.to_string()), "node-0001".to_string());
        let mut template = generator.build_intel_template(&gpus, &cpu, &memory);
        generator.add_chassis_metrics(&mut template);
        // The server renders through a nameless generator.
        IntelGpuMockGenerator::new(None, String::new())
            .render_intel_response(&template, &gpus, &cpu, &memory)
    }

    /// The same series the sysfs reader's host serves, and none of the
    /// ones it never does.
    #[test]
    fn intel_mock_emits_the_real_exporter_series() {
        let out = rendered("Intel Arc A770");
        assert!(!out.contains("{{"), "unfilled placeholder:\n{out}");
        for name in [
            "all_smi_gpu_utilization{",
            "all_smi_gpu_temperature_celsius{",
            "all_smi_gpu_power_consumption_watts{",
            "all_smi_ane_utilization{",
            "all_smi_gpu_info{",
            "all_smi_gpu_engine_utilization{",
            "all_smi_cpu_info{",
            "all_smi_cpu_core_utilization{",
            "all_smi_memory_available_bytes{",
            "all_smi_chassis_info{",
            "all_smi_chassis_power_watts{",
        ] {
            assert!(out.contains(name), "missing {name}");
        }
        for name in [
            "all_smi_intel_driver_version",
            "all_smi_ane_power_watts",
            "all_smi_gpu_fan_speed_rpm",
            "all_smi_gpu_performance_state",
            "all_smi_gpu_temperature_threshold",
            "all_smi_cpu_model{",
            "all_smi_cpu_power_consumption_watts",
            "lib_name=",
            "driver_version=",
        ] {
            assert!(!out.contains(name), "unexpected {name}");
        }
        assert!(out.contains(
            "gpu=\"Intel Arc A770\", instance=\"node-0001\", gpu_uuid=\"Intel-GPU-0000:03:00.0\", gpu_index=\"0\""
        ));
        let info = out
            .lines()
            .find(|l| l.starts_with("all_smi_gpu_info{"))
            .unwrap();
        assert!(info.ends_with(
            "type=\"GPU\", architecture=\"Alchemist (Xe-HPG, A-series)\", device_id=\"0x56a0\", driver=\"i915\", metrics_source=\"sysfs (engine counters)\", pci_bus=\"0000:03:00.0\", source__fan=\"unavailable\", source__frequency=\"DRM sysfs\", source__memory=\"DRM sysfs\", source__power=\"hwmon\", source__temperature=\"hwmon\", source__utilization=\"DRM engine counters\", sycl_capable=\"Yes\", variant=\"Discrete\", vram_total=\"17179869184 bytes\"} 1"
        ), "{info}");
    }

    /// Card utilization is max(render, compute), as the engine reader
    /// derives it, and the chassis power is the summed GPU power.
    #[test]
    fn intel_mock_card_utilization_is_the_busier_of_render_and_compute() {
        let out = rendered("Intel Arc A770");
        let rows = |prefix: &str, index: usize| -> Vec<String> {
            out.lines()
                .filter(|l| l.starts_with(prefix) && l.contains(&format!("gpu_index=\"{index}\"")))
                .map(str::to_string)
                .collect()
        };
        let mut power_sum = 0.0;
        for i in 0..crate::mock::constants::NUM_GPUS {
            let card = value(&rows("all_smi_gpu_utilization{", i)[0]);
            let engines = rows("all_smi_gpu_engine_utilization{", i);
            assert_eq!(engines.len(), DISCRETE_ENGINES.len());
            let pick = |engine: &str| {
                engines
                    .iter()
                    .find(|l| l.contains(&format!("engine=\"{engine}\"")))
                    .map(|l| value(l))
                    .unwrap()
            };
            let primary = pick("render").max(pick("compute"));
            assert!((card - primary).abs() < 1e-9, "card {card} vs {primary}");
            assert!(engines.iter().all(|l| (0.0..=100.0).contains(&value(l))));

            let used = value(&rows("all_smi_gpu_memory_used_bytes{", i)[0]);
            let total = value(&rows("all_smi_gpu_memory_total_bytes{", i)[0]);
            assert_eq!(total, (16u64 * 1024 * 1024 * 1024) as f64);
            assert!(used <= total);
            let power = value(&rows("all_smi_gpu_power_consumption_watts{", i)[0]);
            assert!((DISCRETE_IDLE_WATTS..=DISCRETE_MAX_WATTS).contains(&power));
            let mhz = value(&rows("all_smi_gpu_frequency_mhz{", i)[0]);
            assert!((IDLE_MHZ..=DISCRETE_MAX_MHZ).contains(&mhz));
            power_sum += power;
        }
        let chassis = out
            .lines()
            .find(|l| l.starts_with("all_smi_chassis_power_watts{"))
            .map(value)
            .unwrap();
        assert!(
            (chassis - power_sum).abs() < 0.05,
            "{chassis} vs {power_sum}"
        );
    }

    /// An integrated part reports no VRAM, no temperature series, the
    /// shared-memory note and no compute engine before Meteor Lake.
    #[test]
    fn intel_mock_integrated_part_matches_the_reader() {
        let out = rendered("Intel Iris Xe Graphics (Tiger Lake)");
        assert!(!out.contains("{{"), "unfilled placeholder:\n{out}");
        assert!(!out.contains("all_smi_gpu_temperature_celsius{"));
        assert!(!out.contains("all_smi_chassis_power_watts"));
        assert!(!out.contains("engine=\"compute\""));
        let info = out
            .lines()
            .find(|l| l.starts_with("all_smi_gpu_info{"))
            .unwrap();
        assert!(info.contains("memory=\"Shared system memory (no dedicated VRAM)\""));
        assert!(info.contains("variant=\"Integrated\""));
        assert!(info.contains("gpu_uuid=\"Intel-GPU-0000:00:02.0\""));
        assert!(!info.contains("vram_total"));
        assert!(
            out.lines()
                .filter(|l| l.starts_with("all_smi_gpu_memory_total_bytes{"))
                .all(|l| value(l) == 0.0)
        );
    }

    /// Battlemage binds to `xe`, which exposes no engine busy counters on
    /// a mainline kernel: the reader falls back to GT idle residency, so
    /// there are no engine rows, and derives power from the energy counter.
    #[test]
    fn intel_mock_xe_card_uses_gt_idle_residency() {
        let out = rendered("Intel Arc B-series (Battlemage)");
        assert!(!out.contains("{{"), "unfilled placeholder:\n{out}");
        assert!(!out.contains("all_smi_gpu_engine_utilization"));
        let info = out
            .lines()
            .find(|l| l.starts_with("all_smi_gpu_info{"))
            .unwrap();
        assert!(info.ends_with(
            "type=\"GPU\", architecture=\"Battlemage (Xe2, B-series)\", device_id=\"0xe20b\", driver=\"xe\", metrics_source=\"sysfs (engine counters)\", pci_bus=\"0000:03:00.0\", source__fan=\"unavailable\", source__frequency=\"DRM sysfs\", source__memory=\"DRM sysfs\", source__power=\"energy delta (xe)\", source__temperature=\"hwmon\", source__utilization=\"Xe GT idle residency\", sycl_capable=\"Yes\", variant=\"Discrete\", vram_total=\"12884901888 bytes\"} 1"
        ), "{info}");
    }

    /// The invariants hold on later ticks too, after the server's update
    /// step has moved every value.
    #[test]
    fn intel_mock_invariants_hold_across_ticks() {
        let platform = PlatformType::Intel;
        let mut gpus = generate_gpus("Intel Arc A770", &platform);
        let mut cpu = generate_cpu_metrics(&platform);
        let mut memory = generate_memory_metrics();
        let generator =
            IntelGpuMockGenerator::new(Some("Intel Arc A770".to_string()), "n".to_string());
        let mut template = generator.build_intel_template(&gpus, &cpu, &memory);
        generator.add_chassis_metrics(&mut template);
        for _ in 0..20 {
            for gpu in &mut gpus {
                gpu.update(&platform);
            }
            cpu.update();
            memory.update();
            let out = generator.render_intel_response(&template, &gpus, &cpu, &memory);
            assert!(!out.contains("{{"));
            for line in out.lines().filter(|l| {
                l.starts_with("all_smi_gpu_utilization{")
                    || l.starts_with("all_smi_gpu_engine_utilization{")
            }) {
                assert!((0.0..=100.0).contains(&value(line)), "{line}");
            }
            for line in out
                .lines()
                .filter(|l| l.starts_with("all_smi_gpu_power_consumption_watts{"))
            {
                assert!((DISCRETE_IDLE_WATTS..=DISCRETE_MAX_WATTS).contains(&value(line)));
            }
        }
    }

    /// Process rows (with `ALL_SMI_MOCK_PROCESSES`) point at the card's
    /// reader uuid and never hold more than the card reports used.
    #[test]
    fn intel_mock_process_rows_use_the_reader_uuid() {
        let platform = PlatformType::Intel;
        let gpus = generate_gpus("Intel Arc A770", &platform);
        let identity = IntelIdentity::for_name("Intel Arc A770");
        let view = intel_gpu_view(&identity, 16 << 30, &gpus);
        let mut template = String::new();
        crate::mock::templates::process::add_live_process_template(&mut template, &view);
        let out = crate::mock::templates::process::render_process_response(template, &view);
        assert!(!out.contains("{{"));
        assert!(out.contains("device_uuid=\"Intel-GPU-0000:03:00.0\""));
        for (i, gpu) in view.iter().enumerate() {
            let sum: f64 = out
                .lines()
                .filter(|l| {
                    l.starts_with("all_smi_process_memory_used_bytes{")
                        && l.contains(&format!("gpu_index=\"{i}\""))
                })
                .map(value)
                .sum();
            assert!(sum <= gpu.memory_used_bytes as f64);
            assert!(gpu.memory_used_bytes <= 16 << 30);
        }
    }

    #[test]
    fn memory_sizes_follow_the_card() {
        assert_eq!(intel_gpu_memory_bytes("Intel Arc A770"), 16 << 30);
        assert_eq!(intel_gpu_memory_bytes("Intel Arc A750"), 8 << 30);
        assert_eq!(
            intel_gpu_memory_bytes("Intel Arc B-series (Battlemage)"),
            12 << 30
        );
        assert_eq!(intel_gpu_memory_bytes("Intel Arc B580 12GB"), 12 << 30);
        assert_eq!(intel_gpu_memory_bytes("Intel Iris Xe Graphics"), 0);
        assert_eq!(intel_gpu_memory_bytes("Intel UHD Graphics 770"), 0);
        assert_eq!(intel_gpu_memory_bytes("Intel(R) Arc(TM) Graphics"), 0);
    }

    #[test]
    fn discrete_arc_not_classified_as_integrated() {
        assert!(!is_integrated_name("Intel Arc A770"));
        assert!(!is_integrated_name("Intel Arc B580 12GB"));
        assert!(!is_integrated_name("Intel Arc B-series (Battlemage)"));
        assert!(is_integrated_name(
            "Intel Arc Graphics (Core Ultra / Meteor Lake)"
        ));
    }

    /// The mock's architecture labels agree with the reader's classifier.
    #[cfg(target_os = "linux")]
    #[test]
    fn architecture_labels_match_the_reader_classifier() {
        use all_smi::device::readers::intel_gpu_names::classify_intel_architecture;
        for name in [
            "Intel Arc A770",
            "Intel Arc A750",
            "Intel Arc A580",
            "Intel Arc B-series (Battlemage)",
            "Intel Arc Graphics (Core Ultra / Meteor Lake)",
            "Intel Iris Xe Graphics (Tiger Lake)",
            "Intel UHD Graphics (Rocket Lake)",
        ] {
            let real = classify_intel_architecture(name);
            assert_eq!(
                architecture_of(&name.to_lowercase()),
                (real.label(), real.sycl_capable_label()),
                "{name}"
            );
        }
    }

    /// The device IDs the mock writes resolve back to the same family in the
    /// reader's marketing-name table.
    #[cfg(target_os = "linux")]
    #[test]
    fn device_ids_resolve_to_the_named_family() {
        use all_smi::device::readers::intel_gpu_names::intel_gpu_marketing_name;
        for name in [
            "Intel Arc A770",
            "Intel Arc A750",
            "Intel Arc B-series (Battlemage)",
            "Intel Arc Graphics (Core Ultra / Meteor Lake)",
            "Intel Iris Xe Graphics (Tiger Lake)",
            "Intel UHD Graphics (Rocket Lake)",
        ] {
            let id = IntelIdentity::for_name(name).device_id;
            assert_eq!(intel_gpu_marketing_name(id), name, "{id:#06x}");
        }
    }
}
