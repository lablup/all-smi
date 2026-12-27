//! Mock node representing a single server with multiple GPUs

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

use crate::mock::generator::{
    generate_cpu_metrics, generate_disk_metrics, generate_gpus, generate_memory_metrics,
};
use crate::mock::metrics::{CpuMetrics, GpuMetrics, MemoryMetrics, PlatformType};
use crate::mock::template_engine::{build_response_template, render_response};
use crate::mock::templates::energy::EnergyMeter;
use rand::{RngExt, rng};

/// High-performance template-based mock node
#[allow(dead_code)] // Not read by the mock server; left for a mock-specific cleanup.
pub struct MockNode {
    pub instance_name: String,
    pub gpu_name: String,
    pub gpus: Vec<GpuMetrics>,
    pub cpu: CpuMetrics,
    pub memory: MemoryMetrics,
    pub platform_type: PlatformType,
    pub disk_available_bytes: u64,
    pub disk_total_bytes: u64,
    response_template: String,
    rendered_response: String,
    /// Energy integrated from the power this node serves, tick by tick.
    energy: EnergyMeter,
    pub is_responding: bool, // Whether this node should respond to requests
}

impl MockNode {
    pub fn new(instance_name: String, gpu_name: String, platform: PlatformType) -> Self {
        // Initialize all metrics
        let gpus = generate_gpus(&gpu_name, &platform);
        let cpu = generate_cpu_metrics(&platform);
        let memory = generate_memory_metrics();
        let (disk_total_bytes, disk_available_bytes) = generate_disk_metrics();

        // Build response template once during initialization
        let response_template =
            build_response_template(&instance_name, &gpu_name, &gpus, &cpu, &memory, &platform);

        let mut node = Self {
            instance_name,
            gpu_name,
            gpus,
            cpu,
            memory,
            platform_type: platform,
            disk_available_bytes,
            disk_total_bytes,
            response_template,
            rendered_response: String::new(),
            energy: EnergyMeter::default(),
            is_responding: true, // Start with all nodes responding
        };

        // Render initial response
        node.render_response();
        node
    }

    /// Update all metrics with realistic variations
    pub fn update(&mut self) {
        let mut rng = rng();

        // Update GPU metrics
        for gpu in &mut self.gpus {
            gpu.update(&self.platform_type);
        }

        // Update CPU metrics
        self.cpu.update();

        // Update memory metrics
        self.memory.update();

        // Change disk available bytes by a small amount, up to 1 GiB
        let delta = rng.random_range(-(1024 * 1024 * 1024)..(1024 * 1024 * 1024));
        self.disk_available_bytes = self
            .disk_available_bytes
            .saturating_add_signed(delta)
            .min(self.disk_total_bytes);

        // Re-render response with new values
        self.render_response();
    }

    /// Fast response rendering using string replacement (called every 3 seconds)
    ///
    /// The energy counter integrates the power samples of each rendered
    /// body, as the real collection loop integrates each tick's readings,
    /// and closes the exposition as the last exporter in the chain does.
    fn render_response(&mut self) {
        let mut body = render_response(
            &self.response_template,
            &self.gpus,
            &self.cpu,
            &self.memory,
            self.disk_available_bytes,
            self.disk_total_bytes,
            &self.platform_type,
        );
        self.energy.record(&body, std::time::Instant::now());
        body.push_str(&self.energy.render());
        self.rendered_response = body;
    }

    /// Instant response serving (no processing, just return pre-rendered string)
    pub fn get_response(&self) -> &str {
        &self.rendered_response
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mock_node_creation() {
        let node = MockNode::new(
            "test-node".to_string(),
            "Test GPU".to_string(),
            PlatformType::Nvidia,
        );

        assert_eq!(node.instance_name, "test-node");
        assert_eq!(node.gpu_name, "Test GPU");
        assert_eq!(node.gpus.len(), crate::mock::constants::NUM_GPUS);
        assert!(node.is_responding);

        // Check GPU metrics are initialized with reasonable values
        for gpu in &node.gpus {
            assert!(gpu.utilization >= 0.0 && gpu.utilization <= 100.0);
            assert!(gpu.memory_used_bytes <= gpu.memory_total_bytes);
            assert!(gpu.temperature_celsius >= 20 && gpu.temperature_celsius <= 90);
            assert!(gpu.power_consumption_watts >= 0.0);
            assert!(!gpu.uuid.is_empty());
        }
    }

    #[test]
    fn test_platform_specific_cpu_metrics() {
        // Test NVIDIA platform
        let nvidia_node = MockNode::new(
            "nvidia-node".to_string(),
            "GPU".to_string(),
            PlatformType::Nvidia,
        );
        assert!(nvidia_node.cpu.socket_count >= 1);
        assert!(nvidia_node.cpu.thread_count >= nvidia_node.cpu.core_count);
        assert!(nvidia_node.cpu.p_core_count.is_none());
        assert!(nvidia_node.cpu.e_core_count.is_none());

        // Test Apple platform
        let apple_node = MockNode::new(
            "apple-node".to_string(),
            "GPU".to_string(),
            PlatformType::Apple,
        );
        assert_eq!(apple_node.cpu.socket_count, 1);
        assert!(apple_node.cpu.p_core_count.is_some());
        assert!(apple_node.cpu.e_core_count.is_some());
        assert!(apple_node.cpu.gpu_core_count.is_some());
    }

    #[test]
    fn test_node_update() {
        let mut node = MockNode::new(
            "test-node".to_string(),
            "Test GPU".to_string(),
            PlatformType::Nvidia,
        );

        // Capture initial values
        let initial_gpu_util = node.gpus[0].utilization;
        let initial_cpu_util = node.cpu.utilization;
        let initial_memory_used = node.memory.used_bytes;

        // Update the node
        node.update();

        // Check that values have potentially changed (within bounds)
        assert!(node.gpus[0].utilization >= 0.0 && node.gpus[0].utilization <= 100.0);
        assert!(node.cpu.utilization >= 0.0 && node.cpu.utilization <= 100.0);
        assert!(node.memory.used_bytes <= node.memory.total_bytes);

        // Values should be different (not guaranteed but highly likely with random changes)
        // The update function uses random changes, so we can't guarantee values will change
        // This test mainly verifies that update() doesn't crash and maintains valid ranges
        let _values_changed = node.gpus[0].utilization != initial_gpu_util
            || node.cpu.utilization != initial_cpu_util
            || node.memory.used_bytes != initial_memory_used;
    }

    #[test]
    fn test_response_template_contains_required_metrics() {
        let node = MockNode::new(
            "test-node".to_string(),
            "Test GPU".to_string(),
            PlatformType::Nvidia,
        );
        let response = node.get_response();

        // Check for required GPU metrics
        assert!(response.contains("all_smi_gpu_utilization"));
        assert!(response.contains("all_smi_gpu_memory_used_bytes"));
        assert!(response.contains("all_smi_gpu_memory_total_bytes"));
        assert!(response.contains("all_smi_gpu_temperature_celsius"));
        assert!(response.contains("all_smi_gpu_power_consumption_watts"));
        assert!(response.contains("all_smi_gpu_frequency_mhz"));

        // Check for CPU metrics
        assert!(response.contains("all_smi_cpu_utilization"));
        // Note: socket_count is stored in CpuMetrics but not exported as a metric
        assert!(response.contains("all_smi_cpu_core_count"));

        // Check for memory metrics
        assert!(response.contains("all_smi_memory_total_bytes"));
        assert!(response.contains("all_smi_memory_used_bytes"));

        // Check for disk metrics
        assert!(response.contains("all_smi_disk_total_bytes"));
        assert!(response.contains("all_smi_disk_available_bytes"));

        // Check instance label
        assert!(response.contains("instance=\"test-node\""));
    }

    #[test]
    fn test_apple_platform_specific_metrics() {
        let node = MockNode::new(
            "apple-node".to_string(),
            "Apple M1".to_string(),
            PlatformType::Apple,
        );
        let response = node.get_response();

        // Check for Apple-specific metrics
        assert!(response.contains("all_smi_ane_utilization"));
        assert!(response.contains("all_smi_ane_power_watts"));
        assert!(response.contains("all_smi_thermal_pressure_info"));
        // Apple CPU metrics follow the macOS reader: P/E counts and
        // per-core rows tagged with the tier letter.
        assert!(response.contains("all_smi_cpu_p_core_count"));
        assert!(response.contains("core_type=\"P\""));
        assert!(response.contains("core_type=\"E\""));
        assert!(response.contains("all_smi_cpu_utilization"));
    }

    #[test]
    fn test_failure_simulation() {
        let mut node = MockNode::new(
            "test-node".to_string(),
            "Test GPU".to_string(),
            PlatformType::Nvidia,
        );

        // Node should start as responding
        assert!(node.is_responding);

        // Simulate failure
        node.is_responding = false;
        assert!(!node.is_responding);

        // Simulate recovery
        node.is_responding = true;
        assert!(node.is_responding);
    }

    #[test]
    fn test_disk_size_variations() {
        let node = MockNode::new(
            "test-node".to_string(),
            "Test GPU".to_string(),
            PlatformType::Nvidia,
        );

        // Check that disk sizes are one of the expected values
        use crate::mock::constants::{DISK_SIZE_1TB, DISK_SIZE_4TB, DISK_SIZE_12TB};
        let valid_sizes = [DISK_SIZE_1TB, DISK_SIZE_4TB, DISK_SIZE_12TB];
        assert!(valid_sizes.contains(&node.disk_total_bytes));
        assert!(node.disk_available_bytes <= node.disk_total_bytes);
    }

    #[test]
    fn test_response_performance() {
        let node = MockNode::new(
            "perf-test".to_string(),
            "GPU".to_string(),
            PlatformType::Nvidia,
        );

        // Measure multiple renders to ensure template-based approach is fast
        let start = std::time::Instant::now();
        for _ in 0..1000 {
            let _ = node.get_response();
        }
        let duration = start.elapsed();

        // Should be able to render 1000 responses in under 100ms
        assert!(
            duration.as_millis() < 100,
            "Response rendering too slow: {duration:?}"
        );
    }

    /// Every platform the mock server accepts, with the device name the
    /// server would give it.
    fn every_platform() -> Vec<(PlatformType, String)> {
        use crate::mock::constants::DEFAULT_NVIDIA_GPU_NAME;
        [
            PlatformType::Nvidia,
            PlatformType::Amd,
            PlatformType::Apple,
            PlatformType::Jetson,
            PlatformType::Intel,
            PlatformType::AmdGpu,
            PlatformType::Tenstorrent,
            PlatformType::Rebellions,
            PlatformType::Furiosa,
            PlatformType::Gaudi,
            PlatformType::Neuron,
        ]
        .into_iter()
        .map(|p| {
            let name = crate::mock::server::platform_device_name(&p, DEFAULT_NVIDIA_GPU_NAME);
            (p, name)
        })
        .collect()
    }

    fn node(platform: &PlatformType, name: &str) -> MockNode {
        MockNode::new("node-0001".to_string(), name.to_string(), platform.clone())
    }

    fn samples<'a>(body: &'a str, family: &str) -> Vec<&'a str> {
        let prefix = format!("{family}{{");
        body.lines().filter(|l| l.starts_with(&prefix)).collect()
    }

    fn value(line: &str) -> f64 {
        line.rsplit(' ').next().unwrap().parse().unwrap()
    }

    /// Every platform renders every placeholder, leads with the status
    /// baseline and writes each family once, in the real chain order.
    #[test]
    fn every_platform_serves_a_complete_body_in_exporter_order() {
        use crate::mock::templates::exposition::family_rank;
        for (platform, name) in every_platform() {
            let node = node(&platform, &name);
            let body = node.get_response();
            assert!(
                !body.contains("{{"),
                "{platform:?}: placeholder left:\n{body}"
            );

            let mut lines = body.lines();
            assert_eq!(
                lines.next(),
                Some(
                    "# HELP all_smi_up 1 while the most recent collection cycle is newer than the staleness threshold, 0 before the first cycle and when collection has stalled"
                ),
                "{platform:?}"
            );

            let mut seen = std::collections::HashSet::new();
            let mut last_rank = 0;
            let mut current = "";
            for line in body.lines() {
                let name = match line
                    .strip_prefix("# HELP ")
                    .or_else(|| line.strip_prefix("# TYPE "))
                {
                    Some(rest) => rest.split(' ').next().unwrap(),
                    None => line.split(['{', ' ']).next().unwrap(),
                };
                if name != current {
                    assert!(
                        seen.insert(name.to_string()),
                        "{platform:?}: family {name} is split or repeated"
                    );
                    let rank = family_rank(name);
                    assert!(
                        rank >= last_rank,
                        "{platform:?}: {name} comes after a later exporter's family"
                    );
                    last_rank = rank;
                    current = name;
                }
            }
        }
    }

    /// `all_smi_up` and `all_smi_build_info` carry the exporter's labels,
    /// with the mock's version and the mocked host's OS and architecture.
    #[test]
    fn every_platform_serves_the_status_families() {
        for (platform, name) in every_platform() {
            let node = node(&platform, &name);
            let body = node.get_response();
            let up = samples(body, "all_smi_up");
            assert_eq!(
                up,
                ["all_smi_up{instance=\"node-0001\", hostname=\"node-0001\"} 1"],
                "{platform:?}"
            );
            let build = samples(body, "all_smi_build_info");
            assert_eq!(build.len(), 1, "{platform:?}");
            let (os, arch) = match platform {
                PlatformType::Apple => ("macos", "aarch64"),
                PlatformType::Jetson => ("linux", "aarch64"),
                _ => ("linux", "x86_64"),
            };
            let expected = format!(
                "all_smi_build_info{{instance=\"node-0001\", hostname=\"node-0001\", version=\"{}\", os=\"{os}\", arch=\"{arch}\"}} 1",
                env!("CARGO_PKG_VERSION")
            );
            assert_eq!(build[0], expected, "{platform:?}");
        }
    }

    /// The disk family is exactly what `DiskMetricExporter` writes, and
    /// the available space never exceeds the total, across ticks.
    #[test]
    fn every_platform_serves_the_disk_exporter_family() {
        for (platform, name) in every_platform() {
            let mut node = node(&platform, &name);
            for _ in 0..5 {
                let body = node.get_response();
                let disk: Vec<&str> = body
                    .lines()
                    .filter(|l| l.contains("all_smi_disk_"))
                    .collect();
                assert_eq!(disk.len(), 6, "{platform:?}: {disk:?}");
                let labels = "{instance=\"node-0001\", mount_point=\"/\", index=\"0\"} ";
                let total = samples(body, "all_smi_disk_total_bytes");
                let available = samples(body, "all_smi_disk_available_bytes");
                assert_eq!((total.len(), available.len()), (1, 1), "{platform:?}");
                assert!(total[0].contains(labels) && available[0].contains(labels));
                assert!(value(available[0]) <= value(total[0]), "{platform:?}");
                node.update();
            }
        }
    }

    /// Linux hosts carry the generic chassis reader's identity row and the
    /// summed GPU power; a host without GPU power has no chassis power.
    #[test]
    fn linux_platforms_serve_the_generic_chassis_family() {
        for (platform, name) in every_platform() {
            if platform == PlatformType::Apple {
                continue;
            }
            let node = node(&platform, &name);
            let body = node.get_response();
            assert_eq!(
                samples(body, "all_smi_chassis_info"),
                [
                    "all_smi_chassis_info{hostname=\"node-0001\", instance=\"node-0001\", platform=\"Linux\"} 1"
                ],
                "{platform:?}"
            );
            let gpu_power: f64 = samples(body, "all_smi_gpu_power_consumption_watts")
                .iter()
                .map(|l| value(l))
                .sum();
            let chassis = samples(body, "all_smi_chassis_power_watts");
            if gpu_power > 0.0 {
                assert_eq!(chassis.len(), 1, "{platform:?}");
                assert!((value(chassis[0]) - gpu_power).abs() < 0.01, "{platform:?}");
            } else {
                assert!(chassis.is_empty(), "{platform:?}: {chassis:?}");
            }
        }
    }

    /// The platforms that used to emit the legacy CPU and memory shape now
    /// serve the Linux readers' families, labels and per-CPU rows.
    #[test]
    fn migrated_platforms_serve_the_linux_cpu_and_memory_families() {
        for platform in [
            PlatformType::AmdGpu,
            PlatformType::Tenstorrent,
            PlatformType::Rebellions,
            PlatformType::Furiosa,
            PlatformType::Gaudi,
            PlatformType::Neuron,
        ] {
            let name = crate::mock::server::platform_device_name(
                &platform,
                crate::mock::constants::DEFAULT_NVIDIA_GPU_NAME,
            );
            let node = node(&platform, &name);
            let body = node.get_response();
            assert!(!body.contains("all_smi_cpu_model"), "{platform:?}");

            let info = samples(body, "all_smi_cpu_info");
            assert_eq!(info.len(), 1, "{platform:?}");
            let model = &node.cpu.model;
            let platform_type = if model.contains("Intel") {
                "Intel"
            } else {
                "Amd"
            };
            assert!(
                info[0].starts_with(&format!(
                    "all_smi_cpu_info{{cpu_model=\"{model}\", instance=\"node-0001\", hostname=\"node-0001\", index=\"0\", architecture=\"x86_64\", platform_type=\"{platform_type}\"}}"
                )),
                "{platform:?}: {}",
                info[0]
            );
            assert!(
                model.contains("(R)") || model.contains("Processor"),
                "{model}"
            );

            let base = format!(
                "{{cpu_model=\"{model}\", instance=\"node-0001\", hostname=\"node-0001\", index=\"0\"}} "
            );
            for family in [
                "all_smi_cpu_utilization",
                "all_smi_cpu_socket_count",
                "all_smi_cpu_core_count",
                "all_smi_cpu_thread_count",
                "all_smi_cpu_frequency_mhz",
                "all_smi_cpu_temperature_celsius",
            ] {
                let rows = samples(body, family);
                assert_eq!(rows.len(), 1, "{platform:?}: {family}");
                assert!(rows[0].contains(&base), "{platform:?}: {}", rows[0]);
            }
            assert!(samples(body, "all_smi_cpu_power_consumption_watts").is_empty());

            // The reader counts logical CPUs for cores and threads alike
            // and writes one row per logical CPU.
            let threads = value(samples(body, "all_smi_cpu_thread_count")[0]);
            let cores = value(samples(body, "all_smi_cpu_core_count")[0]);
            assert_eq!(cores, threads, "{platform:?}");
            let core_rows = samples(body, "all_smi_cpu_core_utilization");
            assert_eq!(core_rows.len() as f64, threads, "{platform:?}");
            assert!(
                core_rows
                    .iter()
                    .all(|l| l.contains("core_type=\"C\", cpu_tier=\"C\"}"))
            );

            // Every socket row repeats the overall utilization at the base
            // frequency, as `cpu_linux` fills them.
            let sockets = value(samples(body, "all_smi_cpu_socket_count")[0]) as usize;
            let util = value(samples(body, "all_smi_cpu_utilization")[0]);
            let freq = value(samples(body, "all_smi_cpu_frequency_mhz")[0]);
            let socket_util = samples(body, "all_smi_cpu_socket_utilization");
            let socket_freq = samples(body, "all_smi_cpu_socket_frequency_mhz");
            assert_eq!((socket_util.len(), socket_freq.len()), (sockets, sockets));
            assert!(socket_util.iter().all(|l| value(l) == util));
            assert!(socket_freq.iter().all(|l| value(l) == freq && freq > 0.0));

            let memory_labels = "{instance=\"node-0001\", hostname=\"node-0001\", index=\"0\"} ";
            for family in [
                "all_smi_memory_total_bytes",
                "all_smi_memory_used_bytes",
                "all_smi_memory_available_bytes",
                "all_smi_memory_free_bytes",
                "all_smi_memory_utilization",
            ] {
                let rows = samples(body, family);
                assert_eq!(rows.len(), 1, "{platform:?}: {family}");
                assert!(rows[0].contains(memory_labels), "{}", rows[0]);
            }
            let total = value(samples(body, "all_smi_memory_total_bytes")[0]);
            let used = value(samples(body, "all_smi_memory_used_bytes")[0]);
            assert!(used <= total);
        }
    }

    fn energy_rows(body: &str) -> std::collections::BTreeMap<String, f64> {
        samples(body, "all_smi_energy_consumed_joules_total")
            .into_iter()
            .map(|l| (l[..l.rfind(' ').unwrap()].to_string(), value(l)))
            .collect()
    }

    /// The energy counter has one row per power source the body serves,
    /// with the exporter's labels, and never decreases across ticks.
    #[test]
    fn energy_counter_is_monotonic_and_follows_the_served_power() {
        for (platform, name) in every_platform() {
            let mut node = node(&platform, &name);
            let body = node.get_response().to_string();
            let gpu_power = samples(&body, "all_smi_gpu_power_consumption_watts");
            let powered =
                !gpu_power.is_empty() || !samples(&body, "all_smi_chassis_power_watts").is_empty();
            if !powered {
                assert!(
                    !body.contains("all_smi_energy_consumed_joules_total"),
                    "{platform:?}: energy without any power source"
                );
                continue;
            }
            assert!(
                body.contains("# TYPE all_smi_energy_consumed_joules_total counter\n"),
                "{platform:?}"
            );
            // Nothing is integrated before the second sample.
            assert!(energy_rows(&body).is_empty(), "{platform:?}");

            std::thread::sleep(std::time::Duration::from_millis(5));
            node.update();
            let mut previous = energy_rows(node.get_response());
            for line in samples(node.get_response(), "all_smi_gpu_power_consumption_watts") {
                if value(line) <= 0.0 {
                    continue;
                }
                let uuid = line
                    .split("gpu_uuid=\"")
                    .nth(1)
                    .unwrap()
                    .split('"')
                    .next()
                    .unwrap();
                let index = line
                    .split("gpu_index=\"")
                    .nth(1)
                    .unwrap()
                    .split('"')
                    .next()
                    .unwrap();
                let key = format!(
                    "all_smi_energy_consumed_joules_total{{host=\"node-0001\", scope=\"gpu\", gpu_index=\"{index}\", gpu_uuid=\"{uuid}\"}}"
                );
                assert!(previous.contains_key(&key), "{platform:?}: no row {key}");
            }
            let cpu_power = !samples(&body, "all_smi_cpu_power_consumption_watts").is_empty();
            assert_eq!(
                previous.keys().any(|k| k.contains("scope=\"cpu\"")),
                cpu_power,
                "{platform:?}"
            );

            for _ in 0..5 {
                std::thread::sleep(std::time::Duration::from_millis(2));
                node.update();
                let current = energy_rows(node.get_response());
                for (key, joules) in &previous {
                    let now = current.get(key).copied().unwrap_or(0.0);
                    assert!(now >= *joules, "{platform:?}: {key} fell {joules} -> {now}");
                }
                previous = current;
            }
        }
    }
}
