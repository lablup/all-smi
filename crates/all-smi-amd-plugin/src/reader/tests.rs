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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_max_version_component_validation() {
        // Test that MAX_VERSION_COMPONENT is reasonable for Linux kernel versions
        const {
            assert!(
                MAX_VERSION_COMPONENT >= 99,
                "Should support two-digit version components"
            );
            assert!(
                MAX_VERSION_COMPONENT <= 9999,
                "Should not be excessively large"
            );
        }

        // Common kernel version components should be valid
        let common_versions = vec![
            (6, 12, 0),      // Linux 6.12.0
            (5, 15, 0),      // Linux 5.15.0 LTS
            (30, 10, 1),     // AMD driver version
            (999, 999, 999), // Maximum allowed
        ];

        for (major, minor, patch) in common_versions {
            assert!(
                major <= MAX_VERSION_COMPONENT,
                "Major version {major} should be valid"
            );
            assert!(
                minor <= MAX_VERSION_COMPONENT,
                "Minor version {minor} should be valid"
            );
            assert!(
                patch <= MAX_VERSION_COMPONENT,
                "Patch version {patch} should be valid"
            );
        }
    }

    #[test]
    fn test_version_validation_rejects_invalid() {
        // Test that we reject unreasonable version numbers
        let invalid_versions = vec![
            (1000, 0, 0), // Major too high
            (0, 1000, 0), // Minor too high
            (0, 0, 1000), // Patch too high
            (-1, 0, 0),   // Negative major
            (0, -1, 0),   // Negative minor
            (0, 0, -1),   // Negative patch
        ];

        for (major, minor, patch) in invalid_versions {
            let major_valid = (0..=MAX_VERSION_COMPONENT).contains(&major);
            let minor_valid = (0..=MAX_VERSION_COMPONENT).contains(&minor);
            let patch_valid = (0..=MAX_VERSION_COMPONENT).contains(&patch);

            assert!(
                !(major_valid && minor_valid && patch_valid),
                "Version {major}.{minor}.{patch} should be invalid"
            );
        }
    }

    #[test]
    fn test_memory_validation_constants() {
        // Test memory validation constants are reasonable
        assert_eq!(
            MAX_GPU_MEMORY_BYTES,
            512 * 1024 * 1024 * 1024,
            "Max GPU memory should be 512GB"
        );

        // Current largest AMD GPU is MI325X with 288GB, ensure we support it
        let mi325x_memory: u64 = 288 * 1024 * 1024 * 1024;
        assert!(
            mi325x_memory < MAX_GPU_MEMORY_BYTES,
            "Should support MI325X 288GB memory"
        );

        // Future-proof for potential 400GB models
        let future_memory: u64 = 400 * 1024 * 1024 * 1024;
        assert!(
            future_memory < MAX_GPU_MEMORY_BYTES,
            "Should have headroom for future GPUs"
        );
    }

    #[test]
    fn test_gpu_metric_validation_constants() {
        // Test that validation constants are reasonable
        assert_eq!(MAX_GPU_UTILIZATION, 100.0, "Max utilization should be 100%");
        assert_eq!(
            MAX_GPU_POWER_WATTS, 1000.0,
            "Max power should support high-end GPUs"
        );
        assert_eq!(
            MAX_GPU_TEMP_CELSIUS, 125,
            "Max temp should be above thermal limits"
        );
        assert_eq!(
            MAX_GPU_FREQ_MHZ, 5000,
            "Max frequency should support boost clocks"
        );

        // Real-world values should be within limits
        let mi300x_power = 750.0; // MI300X max TDP
        assert!(
            mi300x_power < MAX_GPU_POWER_WATTS,
            "Should support MI300X power draw"
        );

        let typical_boost_freq = 2500; // Typical AMD GPU boost
        assert!(
            typical_boost_freq < MAX_GPU_FREQ_MHZ,
            "Should support typical boost frequencies"
        );
    }

    #[test]
    fn clamp_fan_rpm_bounds_a_garbled_sensor_reading() {
        // A corrupted or overflowed `libamdgpu_top` sample must never reach
        // `GpuInfo::fan_speed_rpm` (and, from there, the exporter and the
        // TUI) unclamped.
        assert_eq!(clamp_fan_rpm(Some(u32::MAX)), Some(MAX_GPU_FAN_RPM));
        // A real-world reading passes through unchanged.
        assert_eq!(clamp_fan_rpm(Some(1450)), Some(1450));
        // No tachometer stays `None`, not a clamped zero.
        assert_eq!(clamp_fan_rpm(None), None);
    }

    /// The per-poll sensor seam must write the shared conventions exactly:
    /// bare snake_case PCIe numbers, the shared `Fan Speed` string, and the
    /// bare-`MHz` `clock_memory_current`, with no `Current Link` or
    /// `Memory Clock` key left behind to churn the identity label set.
    #[test]
    fn insert_sensor_details_writes_the_shared_reader_conventions() {
        let mut detail = HashMap::new();
        let fan_speed_rpm =
            insert_sensor_details(&mut detail, Some((4, 16)), Some(u32::MAX), Some(1249));

        assert_eq!(fan_speed_rpm, Some(MAX_GPU_FAN_RPM));
        assert_eq!(
            detail
                .get(all_smi::device::readers::detail_keys::PCIE_GEN_CURRENT_DETAIL_KEY)
                .map(String::as_str),
            Some("4")
        );
        assert_eq!(
            detail
                .get(all_smi::device::readers::detail_keys::PCIE_WIDTH_CURRENT_DETAIL_KEY)
                .map(String::as_str),
            Some("16")
        );
        assert_eq!(
            detail
                .get(all_smi::device::readers::detail_keys::FAN_SPEED_DETAIL_KEY)
                .map(String::as_str),
            Some(format!("{MAX_GPU_FAN_RPM} RPM").as_str())
        );
        assert_eq!(
            detail
                .get(all_smi::device::readers::detail_keys::CLOCK_MEMORY_CURRENT_DETAIL_KEY)
                .map(String::as_str),
            Some("1249")
        );
        for absent in [
            "Current Link",
            "Memory Clock",
            "pcie_gen_max",
            "pcie_width_max",
        ] {
            assert!(
                !detail.contains_key(absent),
                "{absent} must not be written: it churned the identity label set"
            );
        }
    }

    /// A poll with no sensors at all writes nothing and leaves the field
    /// `None`, not a clamped zero.
    #[test]
    fn insert_sensor_details_with_no_sensors_writes_nothing() {
        let mut detail = HashMap::new();
        detail.insert("Device Name".to_string(), "AMD Radeon".to_string());
        let fan_speed_rpm = insert_sensor_details(&mut detail, None, None, None);

        assert_eq!(fan_speed_rpm, None);
        assert_eq!(
            detail,
            HashMap::from([("Device Name".to_string(), "AMD Radeon".to_string())])
        );
    }

    /// The MI300X report: hwmon said 148 W and the metric said 0.148.
    #[test]
    fn hwmon_power_is_already_watts() {
        assert_eq!(hwmon_power_watts(148), 148.0);
        assert_eq!(hwmon_power_watts(0), 0.0);
        assert_eq!(hwmon_power_watts(u32::MAX), MAX_GPU_POWER_WATTS);
    }

    /// dGPU tables (format 1, including the MI300 `curr_socket_power`) are
    /// watts and must not be divided.
    #[test]
    fn metrics_socket_power_format_1_is_watts() {
        assert_eq!(metrics_socket_power_watts(1, 148), Some(148.0));
        assert_eq!(metrics_socket_power_watts(1, 0), Some(0.0));
        assert_eq!(
            metrics_socket_power_watts(1, 5000),
            Some(MAX_GPU_POWER_WATTS)
        );
    }

    /// APU tables (formats 2 and 3) keep the milliwatt scaling they had.
    #[test]
    fn metrics_socket_power_formats_2_and_3_are_milliwatts() {
        assert_eq!(metrics_socket_power_watts(2, 15_300), Some(15.3));
        assert_eq!(metrics_socket_power_watts(3, 28_000), Some(28.0));
    }

    /// The driver's unsupported sentinel and an unknown format revision
    /// yield no reading, so the caller falls back to hwmon.
    #[test]
    fn metrics_socket_power_rejects_sentinels_and_unknown_formats() {
        assert_eq!(metrics_socket_power_watts(1, u32::from(u16::MAX)), None);
        assert_eq!(metrics_socket_power_watts(3, u32::MAX), None);
        assert_eq!(metrics_socket_power_watts(0, 148), None);
        assert_eq!(metrics_socket_power_watts(4, 148), None);
    }

    /// Cards with an edge sensor keep reporting it exactly as before,
    /// whatever the junction sensor reads.
    #[test]
    fn temperature_prefers_edge_when_present() {
        assert_eq!(select_temperature_celsius(Some(45), Some(50), Some(70)), 45);
        assert_eq!(select_temperature_celsius(None, Some(50), Some(70)), 50);
        assert_eq!(select_temperature_celsius(Some(0), Some(50), Some(70)), 50);
        // An edge sensor that exists but reads 0 is not replaced by junction.
        assert_eq!(select_temperature_celsius(Some(0), None, Some(70)), 0);
        assert_eq!(select_temperature_celsius(None, Some(0), Some(70)), 0);
    }

    /// MI300-series boards expose no edge sensor at all; report junction.
    #[test]
    fn temperature_falls_back_to_junction_without_edge_sensor() {
        assert_eq!(select_temperature_celsius(None, None, Some(38)), 38);
        assert_eq!(select_temperature_celsius(None, None, None), 0);
        assert_eq!(
            select_temperature_celsius(None, None, Some(400)),
            MAX_GPU_TEMP_CELSIUS
        );
    }

    #[test]
    fn gpu_busy_percent_parses_sysfs_value() {
        assert_eq!(parse_gpu_busy_percent("37\n"), Some(37.0));
        assert_eq!(parse_gpu_busy_percent("0"), Some(0.0));
        assert_eq!(parse_gpu_busy_percent("250"), Some(MAX_GPU_UTILIZATION));
        assert_eq!(parse_gpu_busy_percent(""), None);
        assert_eq!(parse_gpu_busy_percent("-1"), None);
    }

    /// `gpu_metrics_supported` mirrors the `match` in
    /// `libdrm_amdgpu_sys::GpuMetrics::from_raw`. That crate is a transitive
    /// dependency of the pinned `libamdgpu_top`, so its version can move on a
    /// `cargo update` without the pin changing. `from_raw` dispatches on the
    /// four-byte header alone, so a four-byte buffer exercises the whole
    /// decision; the sweep fails in either direction the moment the parser and
    /// the shared table disagree.
    #[test]
    fn gpu_metrics_supported_matches_the_pinned_parser() {
        use all_smi::device::readers::amd_plugin_api::gpu_metrics_supported;

        fn header_bytes(format_revision: u8, content_revision: u8) -> [u8; 4] {
            let mut bytes = [0u8; 4];
            bytes[..2].copy_from_slice(&4u16.to_le_bytes());
            bytes[2] = format_revision;
            bytes[3] = content_revision;
            bytes
        }

        for format_revision in 0..=u8::MAX {
            for content_revision in 0..=u8::MAX {
                let raw = header_bytes(format_revision, content_revision);
                let parsed = !matches!(GpuMetrics::from_raw(&raw), GpuMetrics::Unknown);
                assert_eq!(
                    parsed,
                    gpu_metrics_supported(format_revision, content_revision),
                    "parser and gpu_metrics_supported disagree on format {format_revision} content {content_revision}"
                );
            }
        }

        // The MI300X on amdgpu 6.19 table that the hwmon and
        // gpu_busy_percent fallbacks exist for.
        assert!(matches!(
            GpuMetrics::from_raw(&header_bytes(1, 9)),
            GpuMetrics::Unknown
        ));
        assert!(gpu_metrics_supported(1, 5));
        assert!(!gpu_metrics_supported(1, 9));
    }

    #[test]
    fn a_panicking_card_does_not_hide_the_others() {
        let read = for_each_card(
            ["0000:01:00.0", "0000:02:00.0", "0000:03:00.0", "0000:04:00.0"],
            |card| card.to_string(),
            |card| match card {
                "0000:01:00.0" => panic!("simulated driver panic"),
                "0000:03:00.0" => None,
                _ => Some(card),
            },
        );
        assert_eq!(read, ["0000:02:00.0", "0000:04:00.0"]);
    }

    #[test]
    fn a_recovered_mutex_is_no_longer_poisoned() {
        let mutex = Mutex::new(1);
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            let _guard = mutex.lock().unwrap();
            panic!("simulated driver panic");
        }));
        assert!(panicked.is_err() && mutex.is_poisoned());

        let poisoned = mutex.lock().unwrap_err();
        assert_eq!(*replace_poisoned(&mutex, poisoned, 2), 2);
        assert_eq!(*mutex.lock().expect("no longer poisoned"), 2);
    }
}
