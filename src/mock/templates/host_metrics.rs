//! Host-level CPU and memory series shaped like the real exporters.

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

//! The families, label keys and label order follow
//! `src/api/metrics/cpu.rs` (`CpuMetricExporter`) and
//! `src/api/metrics/memory.rs` (`MemoryMetricExporter`): every CPU series
//! carries `cpu_model, instance, hostname, index`, per-socket series swap
//! `index` for `cpu_index, socket_id`, per-core series carry `core_id,
//! core_type, cpu_tier`, and memory series carry `instance, hostname,
//! index`. Templates that use these helpers render their values through
//! [`render_cpu_metrics`] and [`render_memory_metrics`].

use crate::mock::metrics::{CpuMetrics, MemoryMetrics};

/// What the real CPU reader of a host reports beyond the common fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostCpuProfile {
    /// `architecture` label of `all_smi_cpu_info` (`"arm64"`, `"x86_64"`).
    pub architecture: &'static str,
    /// `platform_type` label of `all_smi_cpu_info`, the `Debug` spelling of
    /// `CpuPlatformType` (`"AppleSilicon"`, `"Intel"`).
    pub platform_type: &'static str,
    /// Whether the reader fills `power_consumption` (macOS IOReport does,
    /// the Linux reader leaves it `None`).
    pub reports_power: bool,
    /// Whether the per-socket row carries a temperature (macOS copies the
    /// SMC die reading onto its single socket; Linux leaves it `None`).
    pub socket_temperature: bool,
}

/// Apple Silicon host as read by `src/device/cpu_macos.rs`.
pub const APPLE_SILICON_CPU: HostCpuProfile = HostCpuProfile {
    architecture: "arm64",
    platform_type: "AppleSilicon",
    reports_power: true,
    socket_temperature: true,
};

/// x86_64 Linux host with an Intel CPU as read by `src/device/cpu_linux.rs`.
pub const LINUX_INTEL_CPU: HostCpuProfile = HostCpuProfile {
    architecture: "x86_64",
    platform_type: "Intel",
    reports_power: false,
    socket_temperature: false,
};

/// P/E split of an Apple Silicon CPU, when the mock CPU carries one.
fn apple_split(cpu: &CpuMetrics) -> Option<(u32, u32)> {
    match (cpu.p_core_count, cpu.e_core_count) {
        (Some(p), Some(e)) => Some((p, e)),
        _ => None,
    }
}

/// Per-core rows in the order the real reader numbers them, as
/// `(core_type, index into CpuMetrics::per_core_utilization)`.
///
/// The mock stores P-core values first. `cpu_macos` numbers M1-M4 cores
/// E-cluster first, so core 0 is an E-core there.
fn core_rows(cpu: &CpuMetrics) -> Vec<(&'static str, usize)> {
    let n = cpu.per_core_utilization.len();
    match apple_split(cpu) {
        Some((p, e)) if n >= (p + e) as usize => {
            let (p, e) = (p as usize, e as usize);
            (0..e)
                .map(|j| ("E", p + j))
                .chain((0..p).map(|j| ("P", j)))
                .collect()
        }
        // Linux reports one row per logical CPU (`sysinfo` CPUs), so a
        // hyperthreaded host has `thread_count` rows; the sibling threads
        // reuse their core's value so the row mean stays the CPU figure.
        _ if n > 0 => (0..(cpu.thread_count as usize).max(n))
            .map(|i| ("C", i % n))
            .collect(),
        _ => Vec::new(),
    }
}

fn family(template: &mut String, name: &str, help: &str) {
    template.push_str(&format!("# HELP {name} {help}\n"));
    template.push_str(&format!("# TYPE {name} gauge\n"));
}

/// Emit the CPU families `CpuMetricExporter` writes for `cpu`.
pub fn add_cpu_metrics(
    template: &mut String,
    instance: &str,
    cpu: &CpuMetrics,
    profile: HostCpuProfile,
) {
    let base = format!(
        "cpu_model=\"{}\", instance=\"{instance}\", hostname=\"{instance}\", index=\"0\"",
        cpu.model
    );

    family(template, "all_smi_cpu_info", "CPU device information");
    template.push_str(&format!(
        "all_smi_cpu_info{{{base}, architecture=\"{}\", platform_type=\"{}\"}} 1\n",
        profile.architecture, profile.platform_type
    ));

    let scalar = |template: &mut String, name: &str, help: &str, value: &str| {
        family(template, name, help);
        template.push_str(&format!("{name}{{{base}}} {value}\n"));
    };

    scalar(
        template,
        "all_smi_cpu_utilization",
        "CPU utilization percentage",
        "{{HOST_CPU_UTIL}}",
    );
    scalar(
        template,
        "all_smi_cpu_socket_count",
        "Number of CPU sockets",
        &cpu.socket_count.to_string(),
    );
    scalar(
        template,
        "all_smi_cpu_core_count",
        "Total number of CPU cores",
        &cpu.core_count.to_string(),
    );
    scalar(
        template,
        "all_smi_cpu_thread_count",
        "Total number of CPU threads",
        &cpu.thread_count.to_string(),
    );
    scalar(
        template,
        "all_smi_cpu_frequency_mhz",
        "CPU frequency in MHz",
        "{{HOST_CPU_FREQ}}",
    );
    if cpu.temperature_celsius.is_some() {
        scalar(
            template,
            "all_smi_cpu_temperature_celsius",
            "CPU temperature in celsius",
            "{{HOST_CPU_TEMP}}",
        );
    }
    if profile.reports_power {
        scalar(
            template,
            "all_smi_cpu_power_consumption_watts",
            "CPU power consumption in watts",
            "{{HOST_CPU_POWER}}",
        );
    }

    add_socket_metrics(template, instance, cpu, profile);

    if let Some((_, _)) = apple_split(cpu) {
        add_apple_cpu_metrics(template, &base, cpu);
    }

    add_core_metrics(template, instance, cpu);
}

fn add_socket_metrics(
    template: &mut String,
    instance: &str,
    cpu: &CpuMetrics,
    profile: HostCpuProfile,
) {
    let sockets = cpu.socket_utilizations.len();
    if sockets == 0 {
        return;
    }
    let labels = |s: usize| {
        format!(
            "cpu_model=\"{}\", instance=\"{instance}\", hostname=\"{instance}\", cpu_index=\"0\", socket_id=\"{s}\"",
            cpu.model
        )
    };
    family(
        template,
        "all_smi_cpu_socket_utilization",
        "Per-socket CPU utilization percentage",
    );
    for s in 0..sockets {
        template.push_str(&format!(
            "all_smi_cpu_socket_utilization{{{}}} {{{{HOST_CPU_SOCKET_UTIL_{s}}}}}\n",
            labels(s)
        ));
    }
    family(
        template,
        "all_smi_cpu_socket_frequency_mhz",
        "Per-socket CPU frequency in MHz",
    );
    for s in 0..sockets {
        template.push_str(&format!(
            "all_smi_cpu_socket_frequency_mhz{{{}}} {{{{HOST_CPU_FREQ}}}}\n",
            labels(s)
        ));
    }
    if profile.socket_temperature && cpu.temperature_celsius.is_some() {
        family(
            template,
            "all_smi_cpu_socket_temperature_celsius",
            "Per-socket CPU temperature in celsius",
        );
        for s in 0..sockets {
            template.push_str(&format!(
                "all_smi_cpu_socket_temperature_celsius{{{}}} {{{{HOST_CPU_TEMP}}}}\n",
                labels(s)
            ));
        }
    }
}

/// The Apple Silicon block of `CpuMetricExporter` plus the per-tier series
/// `cpu_macos` mirrors from it (P before E, fastest first).
fn add_apple_cpu_metrics(template: &mut String, base: &str, cpu: &CpuMetrics) {
    let (p, e) = apple_split(cpu).unwrap_or_default();
    let scalar = |template: &mut String, name: &str, help: &str, value: &str| {
        family(template, name, help);
        template.push_str(&format!("{name}{{{base}}} {value}\n"));
    };
    scalar(
        template,
        "all_smi_cpu_p_core_count",
        "Apple Silicon P-core count",
        &p.to_string(),
    );
    scalar(
        template,
        "all_smi_cpu_e_core_count",
        "Apple Silicon E-core count",
        &e.to_string(),
    );
    if let Some(gpu_cores) = cpu.gpu_core_count {
        scalar(
            template,
            "all_smi_cpu_gpu_core_count",
            "Apple Silicon GPU core count",
            &gpu_cores.to_string(),
        );
    }
    scalar(
        template,
        "all_smi_cpu_p_core_utilization",
        "Apple Silicon P-core utilization percentage",
        "{{HOST_CPU_P_UTIL}}",
    );
    scalar(
        template,
        "all_smi_cpu_e_core_utilization",
        "Apple Silicon E-core utilization percentage",
        "{{HOST_CPU_E_UTIL}}",
    );
    let has_freq = cpu.p_cluster_frequency_mhz.is_some() && cpu.e_cluster_frequency_mhz.is_some();
    if has_freq {
        scalar(
            template,
            "all_smi_cpu_p_cluster_frequency_mhz",
            "Apple Silicon P-cluster frequency in MHz",
            "{{HOST_CPU_P_FREQ}}",
        );
        scalar(
            template,
            "all_smi_cpu_e_cluster_frequency_mhz",
            "Apple Silicon E-cluster frequency in MHz",
            "{{HOST_CPU_E_FREQ}}",
        );
    }

    // Per-tier series. The L2 sizes are the per-cluster figures the repo's
    // own Apple Silicon fixtures use (16 MB P, 4 MB E); the real reader
    // reads them from `hw.perflevelN.l2cachesize`.
    let tiers = [
        ("P", p, "{{HOST_CPU_P_UTIL}}", "{{HOST_CPU_P_FREQ}}", 16),
        ("E", e, "{{HOST_CPU_E_UTIL}}", "{{HOST_CPU_E_FREQ}}", 4),
    ];
    let tier_family =
        |template: &mut String, name: &str, help: &str, pick: &dyn Fn(usize) -> String| {
            family(template, name, help);
            for (i, (label, ..)) in tiers.iter().enumerate() {
                template.push_str(&format!(
                    "{name}{{{base}, cpu_tier=\"{label}\"}} {}\n",
                    pick(i)
                ));
            }
        };
    tier_family(
        template,
        "all_smi_cpu_tier_core_count",
        "Number of cores in a CPU tier",
        &|i| tiers[i].1.to_string(),
    );
    tier_family(
        template,
        "all_smi_cpu_tier_utilization",
        "CPU tier utilization percentage",
        &|i| tiers[i].2.to_string(),
    );
    if has_freq {
        tier_family(
            template,
            "all_smi_cpu_tier_frequency_mhz",
            "CPU tier frequency in MHz (when the platform reports it)",
            &|i| tiers[i].3.to_string(),
        );
    }
    tier_family(
        template,
        "all_smi_cpu_tier_l2_cache_mb",
        "CPU tier L2 cache in MB (when the platform reports it)",
        &|i| tiers[i].4.to_string(),
    );
}

fn add_core_metrics(template: &mut String, instance: &str, cpu: &CpuMetrics) {
    let rows = core_rows(cpu);
    if rows.is_empty() {
        return;
    }
    family(
        template,
        "all_smi_cpu_core_utilization",
        "Per-core CPU utilization percentage",
    );
    for (core_id, (core_type, _)) in rows.iter().enumerate() {
        template.push_str(&format!(
            "all_smi_cpu_core_utilization{{cpu_model=\"{}\", instance=\"{instance}\", hostname=\"{instance}\", core_id=\"{core_id}\", core_type=\"{core_type}\", cpu_tier=\"{core_type}\"}} {{{{HOST_CPU_CORE_{core_id}}}}}\n",
            cpu.model
        ));
    }
}

/// Fill the placeholders [`add_cpu_metrics`] wrote.
///
/// `power_watts` is the value for `all_smi_cpu_power_consumption_watts`
/// when the profile reports power. On Apple Silicon the CPU frequency is
/// the mean of the cluster frequencies, as `cpu_macos` computes it.
pub fn render_cpu_metrics(response: String, cpu: &CpuMetrics, power_watts: f64) -> String {
    let frequency = match (cpu.p_cluster_frequency_mhz, cpu.e_cluster_frequency_mhz) {
        (Some(p), Some(e)) if apple_split(cpu).is_some() => (p + e) / 2,
        _ => cpu.frequency_mhz,
    };
    let mut response = response
        .replace("{{HOST_CPU_UTIL}}", &format!("{:.2}", cpu.utilization))
        .replace("{{HOST_CPU_FREQ}}", &frequency.to_string())
        .replace(
            "{{HOST_CPU_TEMP}}",
            &cpu.temperature_celsius.unwrap_or(0).to_string(),
        )
        .replace("{{HOST_CPU_POWER}}", &format!("{power_watts:.3}"))
        .replace(
            "{{HOST_CPU_P_UTIL}}",
            &format!("{:.2}", cpu.p_core_utilization.unwrap_or(0.0)),
        )
        .replace(
            "{{HOST_CPU_E_UTIL}}",
            &format!("{:.2}", cpu.e_core_utilization.unwrap_or(0.0)),
        )
        .replace(
            "{{HOST_CPU_P_FREQ}}",
            &cpu.p_cluster_frequency_mhz.unwrap_or(0).to_string(),
        )
        .replace(
            "{{HOST_CPU_E_FREQ}}",
            &cpu.e_cluster_frequency_mhz.unwrap_or(0).to_string(),
        );
    // Both readers copy the overall utilization onto every socket row.
    for s in 0..cpu.socket_utilizations.len() {
        response = response.replace(
            &format!("{{{{HOST_CPU_SOCKET_UTIL_{s}}}}}"),
            &format!("{:.2}", cpu.utilization),
        );
    }
    for (core_id, (_, source)) in core_rows(cpu).iter().enumerate() {
        let util = cpu
            .per_core_utilization
            .get(*source)
            .copied()
            .unwrap_or(0.0);
        response = response.replace(
            &format!("{{{{HOST_CPU_CORE_{core_id}}}}}"),
            &format!("{util:.2}"),
        );
    }
    response
}

/// Memory values in the shape `MemoryMetricExporter` writes them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HostMemory {
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
    pub free_bytes: u64,
    pub utilization: f64,
    pub swap_total_bytes: u64,
    pub swap_used_bytes: u64,
    pub buffers_bytes: u64,
    pub cached_bytes: u64,
}

impl HostMemory {
    /// The mock memory state as a Linux host reports it.
    pub fn from_metrics(memory: &MemoryMetrics) -> Self {
        Self {
            total_bytes: memory.total_bytes,
            used_bytes: memory.used_bytes.min(memory.total_bytes),
            available_bytes: memory.available_bytes.min(memory.total_bytes),
            free_bytes: memory.free_bytes.min(memory.total_bytes),
            utilization: f64::from(memory.utilization).clamp(0.0, 100.0),
            swap_total_bytes: memory.swap_total_bytes,
            swap_used_bytes: memory.swap_used_bytes.min(memory.swap_total_bytes),
            buffers_bytes: memory.buffers_bytes,
            cached_bytes: memory.cached_bytes,
        }
    }
}

/// Emit the memory families `MemoryMetricExporter` writes. Swap appears
/// only with a non-zero swap total, buffers and cache only when non-zero,
/// matching the exporter's guards.
pub fn add_memory_metrics(template: &mut String, instance: &str, memory: &HostMemory) {
    let base = format!("instance=\"{instance}\", hostname=\"{instance}\", index=\"0\"");
    let mut scalar = |name: &str, help: &str, value: &str| {
        family(template, name, help);
        template.push_str(&format!("{name}{{{base}}} {value}\n"));
    };
    scalar(
        "all_smi_memory_total_bytes",
        "Total system memory in bytes",
        &memory.total_bytes.to_string(),
    );
    scalar(
        "all_smi_memory_used_bytes",
        "Used system memory in bytes",
        "{{HOST_MEM_USED}}",
    );
    scalar(
        "all_smi_memory_available_bytes",
        "Available system memory in bytes",
        "{{HOST_MEM_AVAILABLE}}",
    );
    scalar(
        "all_smi_memory_free_bytes",
        "Free system memory in bytes",
        "{{HOST_MEM_FREE}}",
    );
    scalar(
        "all_smi_memory_utilization",
        "Memory utilization percentage",
        "{{HOST_MEM_UTIL}}",
    );
    if memory.swap_total_bytes > 0 {
        scalar(
            "all_smi_swap_total_bytes",
            "Total swap space in bytes",
            &memory.swap_total_bytes.to_string(),
        );
        scalar(
            "all_smi_swap_used_bytes",
            "Used swap space in bytes",
            "{{HOST_SWAP_USED}}",
        );
        scalar(
            "all_smi_swap_free_bytes",
            "Free swap space in bytes",
            "{{HOST_SWAP_FREE}}",
        );
    }
    if memory.buffers_bytes > 0 {
        scalar(
            "all_smi_memory_buffers_bytes",
            "Memory used for buffers in bytes",
            "{{HOST_MEM_BUFFERS}}",
        );
    }
    if memory.cached_bytes > 0 {
        scalar(
            "all_smi_memory_cached_bytes",
            "Memory used for cache in bytes",
            "{{HOST_MEM_CACHED}}",
        );
    }
}

/// Fill the placeholders [`add_memory_metrics`] wrote.
pub fn render_memory_metrics(response: String, memory: &HostMemory) -> String {
    response
        .replace("{{HOST_MEM_USED}}", &memory.used_bytes.to_string())
        .replace(
            "{{HOST_MEM_AVAILABLE}}",
            &memory.available_bytes.to_string(),
        )
        .replace("{{HOST_MEM_FREE}}", &memory.free_bytes.to_string())
        .replace("{{HOST_MEM_UTIL}}", &format!("{:.2}", memory.utilization))
        .replace("{{HOST_SWAP_USED}}", &memory.swap_used_bytes.to_string())
        .replace(
            "{{HOST_SWAP_FREE}}",
            &memory
                .swap_total_bytes
                .saturating_sub(memory.swap_used_bytes)
                .to_string(),
        )
        .replace("{{HOST_MEM_BUFFERS}}", &memory.buffers_bytes.to_string())
        .replace("{{HOST_MEM_CACHED}}", &memory.cached_bytes.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apple_cpu() -> CpuMetrics {
        CpuMetrics {
            model: "Apple M2 Max".to_string(),
            utilization: 30.0,
            socket_count: 1,
            core_count: 12,
            thread_count: 12,
            frequency_mhz: 3200,
            temperature_celsius: Some(50),
            power_consumption_watts: Some(10.0),
            socket_utilizations: vec![30.0],
            p_core_count: Some(8),
            e_core_count: Some(4),
            gpu_core_count: Some(38),
            p_core_utilization: Some(40.0),
            e_core_utilization: Some(10.0),
            p_cluster_frequency_mhz: Some(3200),
            e_cluster_frequency_mhz: Some(1400),
            per_core_utilization: (0..12).map(|i| if i < 8 { 40.0 } else { 10.0 }).collect(),
        }
    }

    #[test]
    fn apple_cores_are_numbered_e_cluster_first() {
        let cpu = apple_cpu();
        let mut t = String::new();
        add_cpu_metrics(&mut t, "mac", &cpu, APPLE_SILICON_CPU);
        let out = render_cpu_metrics(t, &cpu, 5.0);
        assert!(!out.contains("{{"), "{out}");
        assert!(out.contains("core_id=\"0\", core_type=\"E\", cpu_tier=\"E\"} 10.00"));
        assert!(out.contains("core_id=\"4\", core_type=\"P\", cpu_tier=\"P\"} 40.00"));
        // The CPU frequency is the mean of the two cluster frequencies.
        assert!(out.contains(
            "all_smi_cpu_frequency_mhz{cpu_model=\"Apple M2 Max\", instance=\"mac\", hostname=\"mac\", index=\"0\"} 2300"
        ));
    }

    #[test]
    fn linux_profile_omits_power_socket_temperature_and_apple_series() {
        let cpu = CpuMetrics {
            p_core_count: None,
            e_core_count: None,
            gpu_core_count: None,
            p_core_utilization: None,
            e_core_utilization: None,
            p_cluster_frequency_mhz: None,
            e_cluster_frequency_mhz: None,
            model: "Intel Core i9-13900K".to_string(),
            thread_count: 24,
            socket_utilizations: vec![31.0],
            ..apple_cpu()
        };
        let mut t = String::new();
        add_cpu_metrics(&mut t, "lx", &cpu, LINUX_INTEL_CPU);
        let out = render_cpu_metrics(t, &cpu, 0.0);
        assert!(!out.contains("{{"), "{out}");
        for absent in [
            "all_smi_cpu_power_consumption_watts",
            "all_smi_cpu_socket_temperature_celsius",
            "all_smi_cpu_p_core_count",
            "all_smi_cpu_tier_",
        ] {
            assert!(!out.contains(absent), "unexpected {absent}");
        }
        // One row per logical CPU, and the socket row repeats the overall
        // utilization, as `cpu_linux` reports them.
        let rows = out
            .lines()
            .filter(|l| l.starts_with("all_smi_cpu_core_utilization{"))
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 24);
        assert!(
            rows.iter()
                .all(|l| l.contains("core_type=\"C\", cpu_tier=\"C\""))
        );
        assert!(out.contains("socket_id=\"0\"} 30.00"), "{out}");
        assert!(out.contains("architecture=\"x86_64\", platform_type=\"Intel\""));
    }
}
