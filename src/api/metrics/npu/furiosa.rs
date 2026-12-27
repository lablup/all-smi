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

use super::exporter_trait::NpuExporter;
use crate::api::metrics::MetricBuilder;
use crate::device::GpuInfo;
use crate::device::readers::detail_keys;

/// Furiosa AI NPU-specific metric exporter.
///
/// Card-level readings (utilization, memory, clock, power, temperature)
/// travel through the generic `all_smi_gpu_*` series. This exporter adds
/// only what the Furiosa reader writes and the generic series cannot carry:
/// the firmware version and the per-PE utilization.
pub struct FuriosaExporter;

impl FuriosaExporter {
    pub fn new() -> Self {
        Self
    }

    fn export_firmware_info(&self, builder: &mut MetricBuilder, info: &GpuInfo, index: usize) {
        if let Some(firmware_version) = info.detail.get("firmware_version") {
            let fw_labels = [
                ("npu", info.name.as_str()),
                ("instance", info.instance.as_str()),
                ("npu_uuid", info.uuid.as_str()),
                ("npu_index", &index.to_string()),
                ("version", firmware_version.as_str()),
            ];
            builder
                .help("all_smi_furiosa_firmware_info", "Furiosa firmware version")
                .type_("all_smi_furiosa_firmware_info", "gauge")
                .metric("all_smi_furiosa_firmware_info", &fw_labels, 1);
        }
    }

    /// One `all_smi_furiosa_pe_utilization_percent` row per PE, in ascending
    /// core order, read from the `pe_utilization_<core>` detail family.
    fn export_pe_utilization(&self, builder: &mut MetricBuilder, info: &GpuInfo, index: usize) {
        const NAME: &str = "all_smi_furiosa_pe_utilization_percent";
        let pes = detail_keys::pe_utilizations(&info.detail);
        if pes.is_empty() {
            return;
        }
        let index = index.to_string();
        builder
            .help(NAME, "Furiosa PE utilization percentage, one row per PE")
            .type_(NAME, "gauge");
        for (core, pct) in pes {
            let core = core.to_string();
            let labels = [
                ("npu", info.name.as_str()),
                ("instance", info.instance.as_str()),
                ("npu_uuid", info.uuid.as_str()),
                ("npu_index", index.as_str()),
                ("pe", core.as_str()),
            ];
            builder.metric(NAME, &labels, pct);
        }
    }
}

impl Default for FuriosaExporter {
    fn default() -> Self {
        Self::new()
    }
}

impl NpuExporter for FuriosaExporter {
    fn can_handle(&self, info: &GpuInfo) -> bool {
        info.name.contains("Furiosa") || info.name.contains("RNGD") || info.name.contains("Warboy")
    }

    fn export_vendor_metrics(
        &self,
        builder: &mut MetricBuilder,
        info: &GpuInfo,
        index: usize,
        _index_str: &str,
    ) {
        if !self.can_handle(info) {
            return;
        }

        self.export_firmware_info(builder, info, index);
        self.export_pe_utilization(builder, info, index);
    }
}

#[cfg(test)]
mod tests {
    use crate::api::metrics::render::{MetricsRenderInputs, render_prometheus_exposition};
    use crate::device::GpuInfo;
    use crate::utils::RuntimeEnvironment;
    use std::collections::HashMap;

    fn furiosa_npu(detail: &[(&str, &str)]) -> GpuInfo {
        GpuInfo {
            uuid: "09512C86-0702-4303-8F43-434445434443".to_string(),
            time: "2026-12-02 10:00:00".to_string(),
            name: "Furiosa RNGD".to_string(),
            device_type: "NPU".to_string(),
            host_id: "node01".to_string(),
            hostname: "node01".to_string(),
            instance: "node01".to_string(),
            utilization: 17.8,
            ane_utilization: 0.0,
            dla_utilization: None,
            tensorcore_utilization: None,
            temperature: 40,
            used_memory: 1024,
            total_memory: 4096,
            frequency: 500,
            power_consumption: 38.0,
            gpu_core_count: None,
            temperature_threshold_slowdown: None,
            temperature_threshold_shutdown: None,
            temperature_threshold_max_operating: None,
            temperature_threshold_acoustic: None,
            performance_state: None,
            fan_speed_rpm: None,
            numa_node_id: None,
            gsp_firmware_mode: None,
            gsp_firmware_version: None,
            nvlink_remote_devices: Vec::new(),
            gpm_metrics: None,
            detail: detail
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<HashMap<_, _>>(),
        }
    }

    /// The full `/metrics` body, as API mode and `snapshot --format
    /// prometheus` render it.
    fn exposition(devices: &[GpuInfo]) -> String {
        let env = RuntimeEnvironment::default();
        render_prometheus_exposition(&MetricsRenderInputs {
            gpu_info: devices,
            process_info: &[],
            cpu_info: &[],
            memory_info: &[],
            storage_info: &[],
            runtime_environment: &env,
            chassis_info: &[],
            vgpu_info: &[],
            mig_info: &[],
            energy_integrator: None,
            ready: true,
            collection: None,
        })
    }

    /// Issue #536: one gauge row per PE, in numeric core order, and no PE
    /// key leaks onto the identity series as a churning label.
    #[test]
    fn furiosa_pe_utilization_gauge_has_one_row_per_pe() {
        let output = exposition(&[furiosa_npu(&[
            ("firmware_version", "2025.3.0"),
            ("pe_utilization_10", "5.00"),
            ("pe_utilization_0", "25.59"),
            ("pe_utilization_1", "10.00"),
        ])]);

        let rows: Vec<&str> = output
            .lines()
            .filter(|l| l.starts_with("all_smi_furiosa_pe_utilization_percent{"))
            .collect();
        assert_eq!(rows.len(), 3, "{output}");
        assert!(
            rows[0].contains(r#"pe="0""#) && rows[0].ends_with(" 25.59"),
            "{}",
            rows[0]
        );
        assert!(
            rows[1].contains(r#"pe="1""#) && rows[1].ends_with(" 10"),
            "{}",
            rows[1]
        );
        assert!(
            rows[2].contains(r#"pe="10""#) && rows[2].ends_with(" 5"),
            "{}",
            rows[2]
        );
        assert!(rows[0].contains(r#"npu_index="0""#), "{}", rows[0]);
        assert!(output.contains(
            "# HELP all_smi_furiosa_pe_utilization_percent Furiosa PE utilization percentage, one row per PE"
        ));

        let info_line = output
            .lines()
            .find(|l| l.starts_with("all_smi_gpu_info{"))
            .expect("identity series");
        assert!(!info_line.contains("pe_utilization"), "{info_line}");
        assert!(info_line.contains("firmware_version"), "{info_line}");
    }

    #[test]
    fn furiosa_without_pe_keys_emits_no_pe_series() {
        let output = exposition(&[furiosa_npu(&[("firmware_version", "2025.3.0")])]);
        assert!(!output.contains("all_smi_furiosa_pe_utilization_percent"));
    }

    /// Issue #536: the vendor series that read `detail` keys no Furiosa
    /// reader writes are gone, even when a row carries those keys; the
    /// firmware series stays.
    #[test]
    fn furiosa_dead_vendor_series_are_not_emitted() {
        let output = exposition(&[furiosa_npu(&[
            ("firmware_version", "2025.3.0"),
            ("utilization", "50"),
            ("compute_utilization", "50"),
            ("memory_used", "1024"),
            ("memory_total", "4096"),
            ("clock_mhz", "500"),
            ("memory_clock_mhz", "1000"),
            ("status", "normal"),
            ("ready", "true"),
            ("driver_version", "1.0"),
            ("device_name", "rngd"),
            ("chip_name", "rngd"),
        ])]);

        for removed in [
            "all_smi_furiosa_utilization_percent",
            "all_smi_furiosa_compute_utilization_percent",
            "all_smi_furiosa_memory_used_bytes",
            "all_smi_furiosa_memory_total_bytes",
            "all_smi_furiosa_clock_mhz",
            "all_smi_furiosa_memory_clock_mhz",
            "all_smi_furiosa_status",
            "all_smi_furiosa_ready",
            "all_smi_furiosa_driver_info",
            "all_smi_furiosa_device_info",
            "all_smi_furiosa_chip_info",
        ] {
            assert!(
                !output.lines().any(|l| l.contains(removed)),
                "`{removed}` must not appear: {output}"
            );
        }
        assert!(
            output.contains("all_smi_furiosa_firmware_info{"),
            "{output}"
        );
    }
}
