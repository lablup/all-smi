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

//! Native Apple Silicon chassis reader using IOReport/SMC APIs
//!
//! Provides chassis-level metrics for Apple Silicon Macs including:
//! - Combined power consumption (CPU + GPU + ANE)
//! - Thermal pressure level
//! - Platform-specific details
//!
//! This reader uses native macOS APIs (no sudo required)

use crate::device::macos_native::{NativeMetricsData, get_native_metrics_manager};
use crate::device::types::APPLE_SILICON_PLATFORM;
use crate::device::{ChassisInfo, ChassisReader};
use crate::utils::get_hostname;
use std::collections::HashMap;

/// Chassis reader for Apple Silicon Macs using native APIs
pub struct AppleSiliconNativeChassisReader {
    hostname: String,
}

impl Default for AppleSiliconNativeChassisReader {
    fn default() -> Self {
        Self::new()
    }
}

impl AppleSiliconNativeChassisReader {
    pub fn new() -> Self {
        Self {
            hostname: get_hostname(),
        }
    }
}

impl ChassisReader for AppleSiliconNativeChassisReader {
    fn get_chassis_info(&self) -> Option<ChassisInfo> {
        // Try to get data from native metrics manager
        let manager = get_native_metrics_manager()?;
        let data = manager.collect_once().ok()?;

        Some(build_chassis_info(&self.hostname, data))
    }
}

/// Assemble the chassis row from one collection.
///
/// A power component without a reading is left out of `detail`, and the total
/// is absent unless both the CPU and the GPU were read. The collectors leave
/// an absent total alone on this platform (see
/// `metrics::gpu_readings::fill_chassis_power`), so GPU power never stands in
/// for the whole package.
fn build_chassis_info(hostname: &str, data: NativeMetricsData) -> ChassisInfo {
    // Build detail map with platform-specific information
    let mut detail = HashMap::new();
    detail.insert("platform".to_string(), APPLE_SILICON_PLATFORM.to_string());
    detail.insert("api".to_string(), "Native (IOReport/SMC)".to_string());

    // Power values must be non-negative and within reasonable bounds (0-10000W)
    let watts = |mw: f64| (mw / 1000.0).clamp(0.0, 10000.0);

    for (key, power_mw) in [
        ("cpu_power_watts", data.cpu_power_mw),
        ("gpu_power_watts", data.gpu_power_mw),
        ("ane_power_watts", data.ane_power_mw),
    ] {
        if let Some(mw) = power_mw {
            detail.insert(key.to_string(), format!("{:.2}", watts(mw)));
        }
    }

    // Add cluster frequency information
    if data.e_cluster_frequency > 0 {
        detail.insert(
            "e_cluster_freq_mhz".to_string(),
            data.e_cluster_frequency.to_string(),
        );
    }
    if data.p_cluster_frequency > 0 {
        detail.insert(
            "p_cluster_freq_mhz".to_string(),
            data.p_cluster_frequency.to_string(),
        );
    }

    ChassisInfo {
        host_id: hostname.to_string(),
        hostname: hostname.to_string(),
        instance: hostname.to_string(),
        // CPU+GPU+ANE, or CPU+GPU when the ANE has no reading
        total_power_watts: data.combined_power_mw.map(watts),
        inlet_temperature: None,  // Not available on Apple Silicon
        outlet_temperature: None, // Not available on Apple Silicon
        thermal_pressure: data.thermal_pressure_level,
        fan_speeds: Vec::new(), // Fan control is managed by macOS
        psu_status: Vec::new(), // Not applicable for laptops/desktops
        detail,
        time: jiff::ZonedDateTime::now()
            .strftime("%Y-%m-%d %H:%M:%S")
            .to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_apple_silicon_native_chassis_reader_creation() {
        let reader = AppleSiliconNativeChassisReader::new();
        assert!(!reader.hostname.is_empty());
    }

    fn data(cpu: Option<f64>, ane: Option<f64>) -> NativeMetricsData {
        use crate::device::macos_native::testing::native_data;
        native_data(cpu, Some(4.0), ane)
    }

    #[cfg(feature = "cli")] // the exporter is part of the CLI
    fn export(info: ChassisInfo) -> String {
        use crate::api::metrics::{MetricExporter, chassis::ChassisMetricExporter};
        ChassisMetricExporter::new(&[info]).export_metrics()
    }

    #[test]
    fn every_component_known_reports_components_and_total() {
        let info = build_chassis_info("mac", data(Some(20.0), Some(0.0)));
        assert_eq!(info.total_power_watts, Some(24.0));
        assert_eq!(info.detail["cpu_power_watts"], "20.00");
        assert_eq!(info.detail["ane_power_watts"], "0.00", "an idle ANE is 0 W");

        #[cfg(feature = "cli")]
        {
            let rendered = export(info);
            for family in ["chassis_power", "chassis_cpu_power", "chassis_ane_power"] {
                assert!(rendered.contains(&format!("all_smi_{family}_watts{{")));
            }
        }
    }

    /// No CPU reading: no CPU component and no total, neither from the reader
    /// nor from the collectors' GPU-only fill-in, and no series for them.
    #[test]
    fn an_unread_cpu_leaves_no_component_and_no_total() {
        let info = build_chassis_info("mac", data(None, None));
        #[cfg(feature = "cli")] // so are the collectors
        let info = {
            let mut info = info;
            crate::metrics::gpu_readings::fill_chassis_power(&mut info, 4.0);
            info
        };
        assert_eq!(info.total_power_watts, None);
        assert!(!info.detail.contains_key("cpu_power_watts"));
        assert!(!info.detail.contains_key("ane_power_watts"));
        assert_eq!(info.detail["gpu_power_watts"], "4.00");

        #[cfg(feature = "cli")]
        {
            let rendered = export(info);
            for family in ["chassis_power", "chassis_cpu_power", "chassis_ane_power"] {
                assert!(
                    !rendered.contains(&format!("all_smi_{family}_watts")),
                    "{family} leaked:\n{rendered}"
                );
            }
            assert!(rendered.contains("all_smi_chassis_gpu_power_watts{"));
        }
    }

    #[test]
    fn an_unread_ane_leaves_the_total_at_cpu_plus_gpu() {
        let info = build_chassis_info("mac", data(Some(20.0), None));
        assert_eq!(info.total_power_watts, Some(24.0));
        assert!(!info.detail.contains_key("ane_power_watts"));
    }
}
