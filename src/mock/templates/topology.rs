//! DGX-like topology mock template (issue #190).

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

//! Topology mock template: synthesizes an HGX-style topology so the
//! Topology tab can be exercised without real NVIDIA hardware.
//!
//! Gated by [`TOPOLOGY_ENV_VAR`] (`ALL_SMI_MOCK_TOPOLOGY=1`). When
//! enabled, produces the two families `HardwareMetricExporter` writes for
//! the topology:
//!
//! * `all_smi_gpu_numa_node_id`: the first half of the GPUs on NUMA 0, the
//!   rest on NUMA 1, as on a two-socket HGX host.
//! * `all_smi_nvlink_remote_device_type`: one row per active link, every
//!   link to an NvSwitch (the HGX layout), [`LINKS_PER_GPU`] links per GPU.
//!
//! The NvLink rows carry no `bandwidth_mb_s` label: the NVML reader never
//! fills the per-link bandwidth, so a real host never serves it, and the
//! Topology tab falls back to its generic `NV` label.
//!
//! The NVIDIA template calls [`add_numa_rows`] and [`add_nvlink_rows`] for
//! both this switch and `ALL_SMI_MOCK_HARDWARE_DETAILS`, so the two share one
//! source and each family is emitted once.

use crate::mock::metrics::GpuMetrics;

/// Environment variable that gates DGX-like topology mock emission.
pub const TOPOLOGY_ENV_VAR: &str = "ALL_SMI_MOCK_TOPOLOGY";

/// `true` when the topology mock is enabled via env var.
pub fn is_topology_enabled() -> bool {
    std::env::var(TOPOLOGY_ENV_VAR)
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false)
}

/// Active NvLinks per GPU on an HGX H100 / B200 board, every one to an
/// NvSwitch. NVML caps the link count at 18 (`NVML_NVLINK_MAX_LINKS`).
pub const LINKS_PER_GPU: u32 = 18;

fn base_labels(gpu_name: &str, instance_name: &str, i: usize, gpu: &GpuMetrics) -> String {
    format!(
        "gpu=\"{gpu_name}\", instance=\"{instance_name}\", gpu_uuid=\"{}\", gpu_index=\"{i}\"",
        gpu.uuid
    )
}

/// `all_smi_gpu_numa_node_id`: the first half of the GPUs on NUMA 0, the
/// rest on NUMA 1. No-op for an empty GPU list.
pub fn add_numa_rows(
    template: &mut String,
    gpu_name: &str,
    instance_name: &str,
    gpus: &[GpuMetrics],
) {
    if gpus.is_empty() {
        return;
    }
    template.push_str(
        "# HELP all_smi_gpu_numa_node_id NUMA node the GPU is attached to (metric is omitted \
         when the host has no NUMA topology or the driver does not report one)\n",
    );
    template.push_str("# TYPE all_smi_gpu_numa_node_id gauge\n");
    let mid = gpus.len() / 2;
    for (i, gpu) in gpus.iter().enumerate() {
        let numa = if i < mid { 0 } else { 1 };
        let labels = base_labels(gpu_name, instance_name, i, gpu);
        template.push_str(&format!("all_smi_gpu_numa_node_id{{{labels}}} {numa}\n"));
    }
}

/// `all_smi_nvlink_remote_device_type`: `links_per_gpu` active links per
/// GPU, every one to an NvSwitch. No-op for an empty GPU list or no links.
pub fn add_nvlink_rows(
    template: &mut String,
    gpu_name: &str,
    instance_name: &str,
    gpus: &[GpuMetrics],
    links_per_gpu: u32,
) {
    if gpus.is_empty() || links_per_gpu == 0 {
        return;
    }
    template.push_str(
        "# HELP all_smi_nvlink_remote_device_type NvLink remote endpoint classification per \
         active link. Value is always 1; classification is carried in the `remote_type` label \
         (gpu / switch / ibmnpu / unknown). Optional `bandwidth_mb_s` label carries the \
         per-link bandwidth hint used by the topology tab's NVn classifier (omitted when the \
         driver does not report it).\n",
    );
    template.push_str("# TYPE all_smi_nvlink_remote_device_type gauge\n");
    for (i, gpu) in gpus.iter().enumerate() {
        let labels = base_labels(gpu_name, instance_name, i, gpu);
        for link in 0..links_per_gpu {
            template.push_str(&format!(
                "all_smi_nvlink_remote_device_type{{{labels}, link_index=\"{link}\", remote_type=\"switch\"}} 1\n"
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::metrics::GpuMetrics;

    fn mk_mock_gpus(count: usize) -> Vec<GpuMetrics> {
        (0..count)
            .map(|i| GpuMetrics {
                uuid: format!("GPU-mock-{i}"),
                utilization: 10.0,
                memory_used_bytes: 1024 * 1024 * 1024,
                memory_total_bytes: 80 * 1024 * 1024 * 1024,
                temperature_celsius: 50,
                power_consumption_watts: 300.0,
                frequency_mhz: 1800,
                ane_utilization_watts: 0.0,
                thermal_pressure_level: None,
            })
            .collect()
    }

    fn add_topology_template(
        out: &mut String,
        gpu_name: &str,
        instance_name: &str,
        gpus: &[GpuMetrics],
    ) {
        add_numa_rows(out, gpu_name, instance_name, gpus);
        add_nvlink_rows(out, gpu_name, instance_name, gpus, LINKS_PER_GPU);
    }

    // Env-var-driven tests are intentionally omitted because rust-test
    // parallelism races on `std::env::set_var`. The gating behaviour
    // is a one-line check (`is_topology_enabled`) and is exercised
    // end-to-end by the mock server integration test.

    #[test]
    fn add_template_emits_numa_and_nvlink_rows() {
        let mut out = String::new();
        add_topology_template(&mut out, "NVIDIA H100", "mock-0", &mk_mock_gpus(8));
        assert!(
            out.contains("all_smi_gpu_numa_node_id"),
            "missing NUMA metric: {out}",
        );
        // 8 GPUs * 18 links, every one to an NvSwitch.
        let link_rows: Vec<&str> = out
            .lines()
            .filter(|l| l.starts_with("all_smi_nvlink_remote_device_type{"))
            .collect();
        assert_eq!(link_rows.len(), 8 * 18, "{out}");
        assert!(
            link_rows
                .iter()
                .all(|l| l.ends_with("remote_type=\"switch\"} 1")),
            "{out}"
        );
    }

    /// The reader never fills the per-link bandwidth, so the label a real
    /// host never serves stays out.
    #[test]
    fn nvlink_rows_carry_no_bandwidth_label() {
        let mut out = String::new();
        add_topology_template(&mut out, "NVIDIA H100", "mock-0", &mk_mock_gpus(2));
        for line in out.lines().filter(|l| !l.starts_with('#')) {
            assert!(!line.contains("bandwidth_mb_s"), "{line}");
        }
    }

    #[test]
    fn two_numa_split() {
        let mut out = String::new();
        add_topology_template(&mut out, "NVIDIA H100", "mock-0", &mk_mock_gpus(8));
        let numa_lines: Vec<&str> = out
            .lines()
            .filter(|l| l.starts_with("all_smi_gpu_numa_node_id{"))
            .collect();
        let zeros = numa_lines.iter().filter(|l| l.ends_with(" 0")).count();
        let ones = numa_lines.iter().filter(|l| l.ends_with(" 1")).count();
        assert_eq!(zeros, 4, "expected 4 GPUs in NUMA 0: {out}");
        assert_eq!(ones, 4, "expected 4 GPUs in NUMA 1: {out}");
    }

    #[test]
    fn empty_gpu_list_is_no_op() {
        let mut out = String::new();
        add_topology_template(&mut out, "NVIDIA H100", "mock-0", &[]);
        assert!(out.is_empty(), "{out}");
    }

    #[test]
    fn every_row_carries_the_instance_label() {
        let mut out = String::new();
        add_topology_template(&mut out, "NVIDIA H100", "dgx-7", &mk_mock_gpus(2));
        for line in out.lines().filter(|l| l.starts_with("all_smi_")) {
            assert!(line.contains("instance=\"dgx-7\""), "{line}");
        }
    }
}
