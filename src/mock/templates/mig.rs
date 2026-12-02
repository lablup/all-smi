//! NVIDIA MIG mock template generator.
//!
//! Simulates a MIG-enabled NVIDIA host by emitting the same Prometheus
//! families that `api/metrics/mig.rs` produces from real NVML data.
//! Controlled at runtime by the `ALL_SMI_MOCK_MIG` environment variable —
//! setting it to any non-empty value adds MIG metrics to NVIDIA mock
//! responses so integration tests and UIs can be exercised without MIG
//! hardware.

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

use crate::mock::metrics::GpuMetrics;

/// Environment variable that gates MIG emission in mock responses.
pub const MIG_ENV_VAR: &str = "ALL_SMI_MOCK_MIG";

/// The MIG layout every mock GPU is partitioned into, as
/// `(compute slices, memory eighths)`: one 3g, one 2g and two 1g instances.
/// That fills all 7 compute slices and all 8 memory slices of an
/// A100 / H100 / B200, the way `3g.40gb + 2g.20gb + 1g.10gb x2` fills an
/// H100 80GB. Profile names and memory sizes follow the board's memory.
const MIG_LAYOUT: &[(u32, u64)] = &[(3, 4), (2, 2), (1, 1), (1, 1)];

/// One provisioned MIG instance of a mock GPU.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MigSlot {
    /// NVML slot index, the `mig_instance` label.
    slot: usize,
    /// Profile name as NVML spells it (`3g.40gb`).
    profile: String,
    /// Framebuffer carve-out in bytes.
    memory_total_bytes: u64,
}

/// The [`MIG_LAYOUT`] instances for a GPU with `memory_total_bytes`.
fn mig_slots(memory_total_bytes: u64) -> Vec<MigSlot> {
    let eighth = memory_total_bytes / 8;
    let eighth_gib = (eighth as f64 / f64::from(1u32 << 30)).round() as u64;
    MIG_LAYOUT
        .iter()
        .enumerate()
        .map(|(slot, &(compute, eighths))| MigSlot {
            slot,
            profile: format!("{compute}g.{}gb", eighth_gib * eighths),
            memory_total_bytes: eighth * eighths,
        })
        .collect()
}

/// `all_smi_gpu_mig_mode` for every GPU: `1` with MIG enabled, `0` without.
/// The MIG reader reports every board whose `mig_mode()` answers, so a
/// MIG-capable GPU with MIG off still has this row.
pub fn add_mig_mode_rows(
    template: &mut String,
    instance_name: &str,
    gpu_name: &str,
    gpus: &[GpuMetrics],
    enabled: bool,
) {
    template.push_str(
        "# HELP all_smi_gpu_mig_mode NVIDIA MIG mode (1=enabled, 0=disabled) per parent GPU\n",
    );
    template.push_str("# TYPE all_smi_gpu_mig_mode gauge\n");
    let mode = u8::from(enabled);
    for (i, gpu) in gpus.iter().enumerate() {
        let labels = format!(
            "gpu_index=\"{i}\", gpu_uuid=\"{}\", gpu=\"{gpu_name}\", instance=\"{instance_name}\", host=\"{instance_name}\"",
            gpu.uuid
        );
        template.push_str(&format!("all_smi_gpu_mig_mode{{{labels}}} {mode}\n"));
    }
}

/// Append MIG metric families unconditionally: MIG mode 1 on every GPU and
/// the [`MIG_LAYOUT`] instances under each. Exposed for unit tests.
pub fn add_mig_template(
    template: &mut String,
    instance_name: &str,
    gpu_name: &str,
    gpus: &[GpuMetrics],
) {
    add_mig_mode_rows(template, instance_name, gpu_name, gpus, true);

    template.push_str(
        "# HELP all_smi_mig_instance_utilization_gpu Per-MIG-instance GPU SM utilization percentage (0-100)\n",
    );
    template.push_str("# TYPE all_smi_mig_instance_utilization_gpu gauge\n");
    emit_instance_family(
        template,
        instance_name,
        gpu_name,
        gpus,
        |i, slot, labels| {
            format!(
                "all_smi_mig_instance_utilization_gpu{{{labels}}} {{{{MIG_UTIL_{i}_{}}}}}\n",
                slot.slot
            )
        },
    );

    template.push_str(
        "# HELP all_smi_mig_instance_utilization_memory Per-MIG-instance memory bandwidth utilization percentage (0-100)\n",
    );
    template.push_str("# TYPE all_smi_mig_instance_utilization_memory gauge\n");
    emit_instance_family(
        template,
        instance_name,
        gpu_name,
        gpus,
        |i, slot, labels| {
            format!(
                "all_smi_mig_instance_utilization_memory{{{labels}}} {{{{MIG_MEMUTIL_{i}_{}}}}}\n",
                slot.slot
            )
        },
    );

    template.push_str(
        "# HELP all_smi_mig_instance_memory_used_bytes Per-MIG-instance framebuffer memory used in bytes\n",
    );
    template.push_str("# TYPE all_smi_mig_instance_memory_used_bytes gauge\n");
    emit_instance_family(
        template,
        instance_name,
        gpu_name,
        gpus,
        |i, slot, labels| {
            format!(
                "all_smi_mig_instance_memory_used_bytes{{{labels}}} {{{{MIG_MEMUSED_{i}_{}}}}}\n",
                slot.slot
            )
        },
    );

    template.push_str(
        "# HELP all_smi_mig_instance_memory_total_bytes Per-MIG-instance framebuffer memory total carve-out in bytes\n",
    );
    template.push_str("# TYPE all_smi_mig_instance_memory_total_bytes gauge\n");
    emit_instance_family(
        template,
        instance_name,
        gpu_name,
        gpus,
        |_, slot, labels| {
            format!(
                "all_smi_mig_instance_memory_total_bytes{{{labels}}} {}\n",
                slot.memory_total_bytes
            )
        },
    );
}

/// Unconditional renderer; used by tests.
pub fn render_mig_response(mut response: String, gpus: &[GpuMetrics]) -> String {
    use rand::{RngExt, rng};
    let mut rng = rng();

    for (i, gpu) in gpus.iter().enumerate() {
        for slot in mig_slots(gpu.memory_total_bytes) {
            let fb_total = slot.memory_total_bytes;
            let active = rng.random_bool(0.7);
            let util = if active {
                rng.random_range(10..90_u32)
            } else {
                0
            };
            let mem_util = if active {
                rng.random_range(5..60_u32)
            } else {
                0
            };
            // An instance holds part of what the parent GPU reports used, in
            // proportion to its carve-out, so the instances never add up to
            // more than the parent.
            let share = if gpu.memory_total_bytes == 0 {
                0
            } else {
                (u128::from(gpu.memory_used_bytes.min(gpu.memory_total_bytes))
                    * u128::from(fb_total)
                    / u128::from(gpu.memory_total_bytes)) as u64
            };
            let used = if active && share >= 2 {
                rng.random_range((share / 2)..=share)
            } else {
                0
            };
            let j = slot.slot;

            response = response
                .replace(&format!("{{{{MIG_UTIL_{i}_{j}}}}}"), &util.to_string())
                .replace(
                    &format!("{{{{MIG_MEMUTIL_{i}_{j}}}}}"),
                    &mem_util.to_string(),
                )
                .replace(&format!("{{{{MIG_MEMUSED_{i}_{j}}}}}"), &used.to_string());
        }
    }

    response
}

/// `true` when the MIG mock mode is enabled via env var.
pub fn is_mig_enabled() -> bool {
    std::env::var(MIG_ENV_VAR)
        .map(|v| !v.is_empty())
        .unwrap_or(false)
}

fn format_instance_labels(
    i: usize,
    slot: &MigSlot,
    instance_name: &str,
    gpu_name: &str,
    gpu_uuid: &str,
) -> String {
    let mig_instance = slot.slot;
    let profile = &slot.profile;
    let gi = mig_instance + 1;
    let ci = 0_u32;
    format!(
        "gpu_index=\"{i}\", gpu_uuid=\"{gpu_uuid}\", gpu=\"{gpu_name}\", instance=\"{instance_name}\", host=\"{instance_name}\", mig_instance=\"{mig_instance}\", mig_uuid=\"MIG-mock-{i}-{mig_instance}\", mig_profile=\"{profile}\", gpu_instance_id=\"{gi}\", compute_instance_id=\"{ci}\""
    )
}

fn emit_instance_family(
    template: &mut String,
    instance_name: &str,
    gpu_name: &str,
    gpus: &[GpuMetrics],
    render_line: impl Fn(usize, &MigSlot, &str) -> String,
) {
    for (i, gpu) in gpus.iter().enumerate() {
        for slot in mig_slots(gpu.memory_total_bytes) {
            let labels = format_instance_labels(i, &slot, instance_name, gpu_name, &gpu.uuid);
            template.push_str(&render_line(i, &slot, &labels));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_gpu(uuid: &str) -> GpuMetrics {
        GpuMetrics {
            uuid: uuid.to_string(),
            utilization: 50.0,
            memory_used_bytes: 20 * (1 << 30),
            memory_total_bytes: 80 * (1 << 30),
            temperature_celsius: 60,
            power_consumption_watts: 300.0,
            frequency_mhz: 1500,
            ane_utilization_watts: 0.0,
            thermal_pressure_level: None,
        }
    }

    #[test]
    fn template_emits_expected_families() {
        let gpus = vec![fake_gpu("GPU-1"), fake_gpu("GPU-2")];
        let mut template = String::new();
        add_mig_template(&mut template, "node-01", "NVIDIA A100", &gpus);

        for family in [
            "all_smi_gpu_mig_mode",
            "all_smi_mig_instance_utilization_gpu",
            "all_smi_mig_instance_utilization_memory",
            "all_smi_mig_instance_memory_used_bytes",
            "all_smi_mig_instance_memory_total_bytes",
        ] {
            assert!(template.contains(family), "missing family {family}");
        }
    }

    #[test]
    fn template_uses_expected_instance_labels() {
        let gpus = vec![fake_gpu("GPU-7")];
        let mut template = String::new();
        add_mig_template(&mut template, "node-42", "NVIDIA H100 80GB HBM3", &gpus);
        assert!(template.contains("host=\"node-42\""));
        assert!(template.contains("gpu_uuid=\"GPU-7\""));
        assert!(template.contains("mig_instance=\"0\""));
        assert!(template.contains("mig_uuid=\"MIG-mock-0-0\""));
        assert!(template.contains("mig_profile=\"3g.40gb\""));
    }

    #[test]
    fn template_emits_one_row_per_instance_per_gpu() {
        let gpus = vec![fake_gpu("GPU-1"), fake_gpu("GPU-2")];
        let mut template = String::new();
        add_mig_template(&mut template, "node", "NVIDIA A100", &gpus);

        let count = template
            .matches("all_smi_mig_instance_utilization_gpu{")
            .count();
        assert_eq!(count, 2 * MIG_LAYOUT.len());
    }

    /// The layout is one a real board can hold: at most 7 compute slices,
    /// and the carve-outs add up to no more than the GPU's memory.
    #[test]
    fn layout_fits_the_board() {
        let compute: u32 = MIG_LAYOUT.iter().map(|(c, _)| c).sum();
        assert!(compute <= 7);
        let total = 80 * (1u64 << 30);
        let slots = mig_slots(total);
        let carved: u64 = slots.iter().map(|s| s.memory_total_bytes).sum();
        assert!(carved <= total);
        let names: Vec<&str> = slots.iter().map(|s| s.profile.as_str()).collect();
        assert_eq!(names, vec!["3g.40gb", "2g.20gb", "1g.10gb", "1g.10gb"]);
    }

    #[test]
    fn mode_rows_follow_the_enabled_flag() {
        let gpus = vec![fake_gpu("GPU-1")];
        let mut template = String::new();
        add_mig_mode_rows(&mut template, "node", "NVIDIA H100", &gpus, false);
        assert!(template.contains("all_smi_gpu_mig_mode{"));
        assert!(template.trim_end().ends_with(" 0"));
        assert!(!template.contains("all_smi_mig_instance_"));
    }

    /// The instances' memory use never exceeds the parent GPU's.
    #[test]
    fn instance_memory_fits_inside_the_parent_use() {
        let gpus = vec![fake_gpu("GPU-1")];
        let mut template = String::new();
        add_mig_template(&mut template, "node", "NVIDIA H100", &gpus);
        let rendered = render_mig_response(template, &gpus);
        let used: u64 = rendered
            .lines()
            .filter(|l| l.starts_with("all_smi_mig_instance_memory_used_bytes{"))
            .map(|l| l.rsplit(' ').next().unwrap().parse::<u64>().unwrap())
            .sum();
        assert!(used <= gpus[0].memory_used_bytes, "{used}");
    }

    #[test]
    fn rendering_substitutes_all_placeholders() {
        let gpus = vec![fake_gpu("GPU-1")];
        let mut template = String::new();
        add_mig_template(&mut template, "node", "NVIDIA A100", &gpus);

        let rendered = render_mig_response(template, &gpus);
        assert!(
            !rendered.contains("{{MIG_"),
            "Placeholders remain unsubstituted:\n{rendered}"
        );
    }

    #[test]
    fn is_mig_enabled_reflects_env_var() {
        let prior = std::env::var(MIG_ENV_VAR).ok();
        // SAFETY: test-only env mutation; only this test writes the variable.
        unsafe {
            std::env::remove_var(MIG_ENV_VAR);
        }
        assert!(!is_mig_enabled());

        // SAFETY: see above.
        unsafe {
            std::env::set_var(MIG_ENV_VAR, "1");
        }
        assert!(is_mig_enabled());

        // SAFETY: see above.
        unsafe {
            std::env::set_var(MIG_ENV_VAR, "");
        }
        assert!(!is_mig_enabled());

        // SAFETY: see above.
        unsafe {
            match prior {
                Some(v) => std::env::set_var(MIG_ENV_VAR, v),
                None => std::env::remove_var(MIG_ENV_VAR),
            }
        }
    }
}
