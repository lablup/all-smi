//! Exposition-wide pieces every mock shares with the real `/metrics` body.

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

//! * [`add_status_metrics`]: `all_smi_up` and `all_smi_build_info`, as
//!   `src/api/metrics/exporter_status.rs` writes them.
//! * [`add_linux_chassis_metrics`] / [`render_linux_chassis_power`]: the
//!   generic Linux chassis reader's identity row plus the summed GPU power
//!   the collection loop attaches (`src/api/collection_loop.rs`).
//! * [`order_families`]: the family order of `render_prometheus_exposition`
//!   (`src/api/metrics/render.rs`): status, GPU/NPU, process, CPU, memory,
//!   disk, runtime, chassis, vGPU, MIG, hardware, energy.

use std::collections::HashMap;

/// Placeholder for the Linux chassis power sample.
const LINUX_CHASSIS_POWER: &str = "{{LINUX_CHASSIS_POWER}}";

/// The per-device power family the chassis total and the energy counter
/// are derived from.
pub const GPU_POWER_FAMILY: &str = "all_smi_gpu_power_consumption_watts";

/// The operating system and architecture a real exporter on the mocked
/// host was built for, which `all_smi_build_info` reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildTarget {
    /// `std::env::consts::OS` of that build (`"linux"`, `"macos"`).
    pub os: &'static str,
    /// `std::env::consts::ARCH` of that build (`"x86_64"`, `"aarch64"`).
    pub arch: &'static str,
}

impl BuildTarget {
    /// The build a host with this `all_smi_cpu_info` `architecture` label
    /// runs. The Linux reader copies `uname -m` (`x86_64`, `aarch64`); the
    /// macOS reader reports `arm64`, which Rust spells `aarch64`.
    pub fn for_host(macos: bool, cpu_architecture: &str) -> Self {
        let arch = match cpu_architecture {
            "x86_64" => "x86_64",
            _ => "aarch64",
        };
        let os = if macos { "macos" } else { "linux" };
        Self { os, arch }
    }

    /// The target for a template, read from its `all_smi_cpu_info` row.
    pub fn from_template(template: &str, macos: bool) -> Self {
        let architecture = template
            .lines()
            .find(|l| l.starts_with("all_smi_cpu_info{"))
            .and_then(|l| label_value(l, "architecture"))
            .unwrap_or("x86_64");
        Self::for_host(macos, architecture)
    }
}

fn push_family(template: &mut String, name: &str, help: &str, kind: &str) {
    template.push_str(&format!("# HELP {name} {help}\n"));
    template.push_str(&format!("# TYPE {name} {kind}\n"));
}

/// Emit `all_smi_up` and `all_smi_build_info` with the exporter's labels.
///
/// The mock serves a body only after its first render, which is the state
/// the real exporter reports as `all_smi_up 1`. `version` is the mock
/// binary's own crate version, the same constant the real exporter reads.
pub fn add_status_metrics(template: &mut String, instance: &str, target: BuildTarget) {
    let host = format!("instance=\"{instance}\", hostname=\"{instance}\"");
    push_family(
        template,
        "all_smi_up",
        "1 while the most recent collection cycle is newer than the staleness threshold, 0 before the first cycle and when collection has stalled",
        "gauge",
    );
    template.push_str(&format!("all_smi_up{{{host}}} 1\n"));
    push_family(
        template,
        "all_smi_build_info",
        "Build information for the running all-smi binary; always 1",
        "gauge",
    );
    template.push_str(&format!(
        "all_smi_build_info{{{host}, version=\"{}\", os=\"{}\", arch=\"{}\"}} 1\n",
        env!("CARGO_PKG_VERSION"),
        target.os,
        target.arch
    ));
}

/// The generic Linux chassis reader's series: `platform="Linux"` identity
/// and the chassis power the collection loop fills with the summed GPU
/// power. DMI labels and ACPI thermal zones are host-specific and left out.
pub fn add_linux_chassis_metrics(template: &mut String, instance: &str) {
    let host = format!("hostname=\"{instance}\", instance=\"{instance}\"");
    push_family(
        template,
        "all_smi_chassis_info",
        "Chassis/node identification information",
        "gauge",
    );
    template.push_str(&format!(
        "all_smi_chassis_info{{{host}, platform=\"Linux\"}} 1\n"
    ));
    push_family(
        template,
        "all_smi_chassis_power_watts",
        "Total chassis power consumption in watts",
        "gauge",
    );
    template.push_str(&format!(
        "all_smi_chassis_power_watts{{{host}}} {LINUX_CHASSIS_POWER}\n"
    ));
}

/// The value of a `name{...} value` sample line.
pub fn sample_value(line: &str) -> Option<f64> {
    line.rsplit(' ').next()?.parse().ok()
}

/// The value of label `key` on a sample line.
pub fn label_value<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let open = line.find('{')?;
    let labels = &line[open + 1..line.rfind('}')?];
    let mut rest = labels;
    while !rest.is_empty() {
        let eq = rest.find("=\"")?;
        let name = rest[..eq].trim_start_matches([',', ' ']);
        let value_start = eq + 2;
        let mut end = value_start;
        let bytes = rest.as_bytes();
        while end < bytes.len() && bytes[end] != b'"' {
            end += if bytes[end] == b'\\' { 2 } else { 1 };
        }
        if name == key {
            return rest.get(value_start..end);
        }
        rest = rest.get(end + 1..).unwrap_or("");
    }
    None
}

/// Sum of the rendered per-device power samples, which is what the
/// collection loop attaches to the chassis (`total_power_watts`).
pub fn summed_gpu_power(response: &str) -> f64 {
    response
        .lines()
        .filter(|l| l.starts_with(GPU_POWER_FAMILY) && l[GPU_POWER_FAMILY.len()..].starts_with('{'))
        .filter_map(sample_value)
        .filter(|w| *w >= 0.0)
        .sum()
}

/// Fill the chassis power that [`add_linux_chassis_metrics`] wrote from the
/// GPU power the body already carries, or drop the family when that sum is
/// not positive (the collection loop attaches it only then).
pub fn render_linux_chassis_power(response: String) -> String {
    if !response.contains(LINUX_CHASSIS_POWER) {
        return response;
    }
    let total = summed_gpu_power(&response);
    if total > 0.0 {
        return response.replace(LINUX_CHASSIS_POWER, &format!("{total:.2}"));
    }
    let mut out = String::with_capacity(response.len());
    for line in response.lines() {
        let family_line = line
            == "# HELP all_smi_chassis_power_watts Total chassis power consumption in watts"
            || line == "# TYPE all_smi_chassis_power_watts gauge"
            || line.contains(LINUX_CHASSIS_POWER);
        if !family_line {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// Position of a family in the real exporter chain.
pub fn family_rank(name: &str) -> u8 {
    const PROCESS: &[&str] = &[
        "all_smi_process_memory_used_bytes",
        "all_smi_process_start_time_seconds",
        "all_smi_process_cpu_percent",
    ];
    const RUNTIME: &[&str] = &[
        "all_smi_container_runtime_info",
        "all_smi_kubernetes_pod_info",
        "all_smi_runtime_environment",
        "all_smi_virtualization_info",
    ];
    const MIG: &[&str] = &["all_smi_gpu_mig_mode"];
    const HARDWARE: &[&str] = &[
        "all_smi_gpu_numa_node_id",
        "all_smi_gpu_gsp_firmware_mode",
        "all_smi_gpu_gsp_firmware_version_info",
        "all_smi_nvlink_remote_device_type",
        "all_smi_gpu_sm_occupancy",
        "all_smi_gpu_memory_bandwidth_utilization",
    ];
    match name {
        "all_smi_up" | "all_smi_build_info" => 0,
        n if PROCESS.contains(&n) => 2,
        n if n.starts_with("all_smi_cpu_") => 3,
        n if n.starts_with("all_smi_memory_") || n.starts_with("all_smi_swap_") => 4,
        n if n.starts_with("all_smi_disk_") => 5,
        n if RUNTIME.contains(&n) => 6,
        n if n.starts_with("all_smi_chassis_") => 7,
        n if n.starts_with("all_smi_vgpu_") => 8,
        n if MIG.contains(&n) || n.starts_with("all_smi_mig_") => 9,
        n if HARDWARE.contains(&n) => 10,
        "all_smi_energy_consumed_joules_total" => 11,
        _ => 1,
    }
}

/// What a template line is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineKind {
    Help,
    Type,
    Sample,
}

/// The family a line belongs to and its kind, ignoring leading
/// `{{MARKER}}` tokens a template may glue onto it. `None` for lines that
/// name no family.
fn line_family(line: &str) -> Option<(&str, LineKind)> {
    let mut rest = line;
    while let Some(stripped) = rest.strip_prefix("{{") {
        rest = stripped.split_once("}}").map_or("", |(_, tail)| tail);
    }
    let (rest, kind) = if let Some(r) = rest.strip_prefix("# HELP ") {
        (r, LineKind::Help)
    } else if let Some(r) = rest.strip_prefix("# TYPE ") {
        (r, LineKind::Type)
    } else {
        (rest, LineKind::Sample)
    };
    let end = rest.find(['{', ' ']).unwrap_or(rest.len());
    let name = &rest[..end];
    name.starts_with("all_smi_").then_some((name, kind))
}

/// Reorder a template's families into the real exporter's chain order.
///
/// The real renderer writes every family once, in the order a family is
/// first seen while the exporters run in chain order. This keeps each
/// family's lines together (merging repeats under the first `# HELP` /
/// `# TYPE` pair) and stably sorts the families by their exporter, so the
/// GPU/NPU families keep the order the platform template wrote them in.
pub fn order_families(template: &str) -> String {
    struct Block<'a> {
        rank: u8,
        lines: Vec<&'a str>,
        has_help: bool,
        has_type: bool,
    }
    let mut blocks: Vec<Block<'_>> = Vec::new();
    let mut index: HashMap<&str, usize> = HashMap::new();
    let mut current: Option<usize> = None;

    for line in template.lines() {
        let Some((name, kind)) = line_family(line) else {
            // Lines naming no family stay with the family before them.
            match current {
                Some(i) => blocks[i].lines.push(line),
                None => {
                    blocks.push(Block {
                        rank: 0,
                        lines: vec![line],
                        has_help: false,
                        has_type: false,
                    });
                    current = Some(blocks.len() - 1);
                }
            }
            continue;
        };
        let i = *index.entry(name).or_insert_with(|| {
            blocks.push(Block {
                rank: family_rank(name),
                lines: Vec::new(),
                has_help: false,
                has_type: false,
            });
            blocks.len() - 1
        });
        current = Some(i);
        let block = &mut blocks[i];
        let is_help = kind == LineKind::Help;
        let is_type = kind == LineKind::Type;
        if (is_help && block.has_help) || (is_type && block.has_type) {
            continue;
        }
        block.has_help |= is_help;
        block.has_type |= is_type;
        block.lines.push(line);
    }

    blocks.sort_by_key(|b| b.rank);
    let mut out = String::with_capacity(template.len());
    for block in blocks {
        for line in block.lines {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_metrics_carry_the_exporter_labels() {
        let mut t = String::new();
        add_status_metrics(&mut t, "node-0001", BuildTarget::for_host(false, "x86_64"));
        assert!(t.contains("# TYPE all_smi_up gauge\nall_smi_up{instance=\"node-0001\", hostname=\"node-0001\"} 1\n"));
        assert!(t.contains(&format!(
            "all_smi_build_info{{instance=\"node-0001\", hostname=\"node-0001\", version=\"{}\", os=\"linux\", arch=\"x86_64\"}} 1\n",
            env!("CARGO_PKG_VERSION")
        )));
        assert_eq!(BuildTarget::for_host(true, "arm64").os, "macos");
        assert_eq!(BuildTarget::for_host(true, "arm64").arch, "aarch64");
    }

    #[test]
    fn label_value_reads_each_label() {
        let line = "m{gpu=\"A \\\"B\\\"\", instance=\"n\", gpu_uuid=\"U-1\", gpu_index=\"3\"} 12.5";
        assert_eq!(label_value(line, "instance"), Some("n"));
        assert_eq!(label_value(line, "gpu_uuid"), Some("U-1"));
        assert_eq!(label_value(line, "gpu_index"), Some("3"));
        assert_eq!(label_value(line, "missing"), None);
        assert_eq!(sample_value(line), Some(12.5));
    }

    #[test]
    fn chassis_power_is_the_summed_gpu_power_or_absent() {
        let gpu = |w: &str| {
            format!(
                "{GPU_POWER_FAMILY}{{gpu=\"g\", instance=\"n\", gpu_uuid=\"u\", gpu_index=\"0\"}} {w}\n"
            )
        };
        let mut t = gpu("100.250") + &gpu("50.000");
        add_linux_chassis_metrics(&mut t, "n");
        let out = render_linux_chassis_power(t);
        assert!(
            out.contains("all_smi_chassis_power_watts{hostname=\"n\", instance=\"n\"} 150.25\n")
        );
        assert!(out.contains(
            "all_smi_chassis_info{hostname=\"n\", instance=\"n\", platform=\"Linux\"} 1\n"
        ));

        let mut t = gpu("0.000");
        add_linux_chassis_metrics(&mut t, "n");
        let out = render_linux_chassis_power(t);
        assert!(!out.contains("all_smi_chassis_power_watts"), "{out}");
        assert!(out.contains("all_smi_chassis_info{"));
    }

    #[test]
    fn families_follow_the_exporter_chain() {
        let t = "\
# HELP all_smi_disk_total_bytes d
# TYPE all_smi_disk_total_bytes gauge
all_smi_disk_total_bytes{instance=\"n\"} 1
# HELP all_smi_gpu_numa_node_id h
all_smi_gpu_numa_node_id{gpu=\"g\"} 0
# HELP all_smi_vgpu_active v
all_smi_vgpu_active{gpu=\"g\"} 1
# HELP all_smi_chassis_info c
all_smi_chassis_info{hostname=\"n\"} 1
# HELP all_smi_gpu_utilization u
all_smi_gpu_utilization{gpu=\"g\"} 5
{{MARKER}}# HELP all_smi_dla_utilization x
all_smi_dla_utilization{gpu=\"g\"} 5
{{END}}# HELP all_smi_gpu_info i
all_smi_gpu_info{gpu=\"g\"} 1
# HELP all_smi_memory_total_bytes m
all_smi_memory_total_bytes{instance=\"n\"} 1
# HELP all_smi_cpu_info c
all_smi_cpu_info{instance=\"n\"} 1
# HELP all_smi_gpu_utilization u
all_smi_gpu_utilization{gpu=\"h\"} 6
# HELP all_smi_up u
all_smi_up{instance=\"n\"} 1
";
        let out = order_families(t);
        let families: Vec<&str> = out
            .lines()
            .filter_map(line_family)
            .filter(|(_, kind)| *kind == LineKind::Help)
            .map(|(name, _)| name)
            .collect();
        assert_eq!(
            families,
            [
                "all_smi_up",
                "all_smi_gpu_utilization",
                "all_smi_dla_utilization",
                "all_smi_gpu_info",
                "all_smi_cpu_info",
                "all_smi_memory_total_bytes",
                "all_smi_disk_total_bytes",
                "all_smi_chassis_info",
                "all_smi_vgpu_active",
                "all_smi_gpu_numa_node_id",
            ]
        );
        // Repeated families are merged under one HELP.
        assert_eq!(out.matches("# HELP all_smi_gpu_utilization").count(), 1);
        assert!(out.contains(
            "all_smi_gpu_utilization{gpu=\"g\"} 5\nall_smi_gpu_utilization{gpu=\"h\"} 6\n"
        ));
        // A marker glued onto a family's HELP line moves with that family.
        assert!(
            out.contains("{{MARKER}}# HELP all_smi_dla_utilization x\nall_smi_dla_utilization")
        );
    }
}
