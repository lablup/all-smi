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

//! Shared Prometheus exposition renderer.
//!
//! Both the live `api::handlers::metrics_handler` and the one-shot
//! `snapshot --format prometheus` path call into
//! [`render_prometheus_exposition`]. This guarantees that given identical
//! inputs, the two paths produce byte-identical output — which is the
//! acceptance criterion for the `snapshot` subcommand:
//!
//! > `all-smi snapshot --format prometheus` byte-for-byte matches a single
//! > scrape of `api` mode's `/metrics` for the same data.
//!
//! The exporter chain mirrors the original ordering encoded in
//! `metrics_handler` before extraction (gpu → npu → process → cpu → memory
//! → disk → runtime → chassis → vgpu → mig → hardware). Every exporter
//! writes into one [`MetricBuilder`], which emits each metric family once
//! (one `# HELP`, one `# TYPE`, contiguous samples) in the order the family
//! was first seen, so the exporter order above still holds at family
//! granularity while the body stays valid for strict text-format parsers
//! on multi-device hosts (issue #503).

use crate::api::collection_health::CollectionStats;
use crate::device::{
    ChassisInfo, CpuInfo, GpuInfo, MemoryInfo, MigGpuInfo, ProcessInfo, VgpuHostInfo,
};
use crate::metrics::energy::{EnergyScope, PowerIntegrator};
use crate::metrics::gpu_readings::no_chassis_power;
use crate::storage::info::StorageInfo;
use crate::utils::RuntimeEnvironment;

use super::{
    MetricBuilder, MetricExporter, chassis::ChassisMetricExporter, cpu::CpuMetricExporter,
    disk::DiskMetricExporter, energy::EnergyMetricExporter,
    exporter_status::ExporterStatusMetricExporter, gpu::GpuMetricExporter,
    hardware::HardwareMetricExporter, memory::MemoryMetricExporter, mig::MigMetricExporter,
    npu::NpuMetricExporter, process::ProcessMetricExporter, runtime::RuntimeMetricExporter,
    vgpu::VgpuMetricExporter,
};

#[cfg(test)]
thread_local! {
    /// Number of renders performed on the current thread. Lets tests prove
    /// that `/metrics` serves the body rendered by the collection loop
    /// instead of rendering per request (issue #503).
    pub(crate) static RENDER_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Borrowed references to the metric sources that feed the exposition.
///
/// Keeping this as a struct of references (rather than taking the full
/// `AppState` or `Snapshot` by reference) lets both callers build it
/// on-the-fly without cloning, and documents exactly which fields the
/// exposition depends on.
pub struct MetricsRenderInputs<'a> {
    pub gpu_info: &'a [GpuInfo],
    pub process_info: &'a [ProcessInfo],
    pub cpu_info: &'a [CpuInfo],
    pub memory_info: &'a [MemoryInfo],
    pub storage_info: &'a [StorageInfo],
    pub runtime_environment: &'a RuntimeEnvironment,
    pub chassis_info: &'a [ChassisInfo],
    pub vgpu_info: &'a [VgpuHostInfo],
    pub mig_info: &'a [MigGpuInfo],
    /// Energy integrator backing the
    /// `all_smi_energy_consumed_joules_total` counter (issue #191).
    /// `None` when the caller has no accountant to surface (e.g.
    /// `snapshot --format prometheus` runs without a live integrator);
    /// the exporter then omits the metric family entirely.
    pub energy_integrator: Option<&'a PowerIntegrator>,
    /// Whether at least one collection cycle has populated the source of
    /// these inputs (issue #324). Drives the `all_smi_up` gauge.
    ///
    /// The live `/metrics` handler passes `!AppState::loading`; the
    /// one-shot `snapshot --format prometheus` path passes `true`
    /// because it collects synchronously before rendering. Byte-identical
    /// parity between the two paths therefore still holds for the same
    /// data *and* the same readiness.
    pub ready: bool,
    /// State of the collection loop (issue #572). `None` outside the live
    /// server; the collection families are then omitted.
    pub collection: Option<&'a CollectionStats>,
}

/// Render the Prometheus exposition string for the given inputs.
///
/// The output is never empty: [`ExporterStatusMetricExporter`] emits
/// `all_smi_up` and `all_smi_build_info` unconditionally (issue #324).
/// Every *device* exporter in the chain still self-filters, so
/// non-applicable hosts (e.g. non-NVIDIA for NVLink/MIG/vGPU) contribute
/// nothing beyond that baseline.
pub fn render_prometheus_exposition(inputs: &MetricsRenderInputs<'_>) -> String {
    #[cfg(test)]
    RENDER_COUNT.with(|count| count.set(count.get() + 1));

    // One builder for the whole exposition: it groups samples by family, so
    // each family is written once even when several devices, or several
    // exporters, contribute to it (issue #503).
    let mut builder = MetricBuilder::new();

    // Baseline first (issue #324), so a consumer that reads only the head
    // of the response, or scrapes before the first collection cycle has
    // landed, still learns whether this exporter is up and which build it
    // is. Everything below this line self-filters; this block does not.
    let status_exporter = ExporterStatusMetricExporter::new(inputs.ready, inputs.collection);
    status_exporter.export_into(&mut builder);

    // Export GPU/NPU metrics
    if !inputs.gpu_info.is_empty() {
        // Export GPU/NPU metrics together since the exporters handle filtering
        let gpu_exporter = GpuMetricExporter::new(inputs.gpu_info);
        gpu_exporter.export_into(&mut builder);

        let npu_exporter = NpuMetricExporter::new(inputs.gpu_info);
        npu_exporter.export_into(&mut builder);
    }

    // Export process metrics
    if !inputs.process_info.is_empty() {
        let process_exporter = ProcessMetricExporter::new(inputs.process_info);
        process_exporter.export_into(&mut builder);
    }

    // Export CPU metrics
    if !inputs.cpu_info.is_empty() {
        let cpu_exporter = CpuMetricExporter::new(inputs.cpu_info);
        cpu_exporter.export_into(&mut builder);
    }

    // Export memory metrics
    if !inputs.memory_info.is_empty() {
        let memory_exporter = MemoryMetricExporter::new(inputs.memory_info);
        memory_exporter.export_into(&mut builder);
    }

    // Export disk metrics
    if !inputs.storage_info.is_empty() {
        let disk_exporter = DiskMetricExporter::new(inputs.storage_info);
        disk_exporter.export_into(&mut builder);
    }

    // Export runtime environment metrics (self-filters: a
    // `RuntimeEnvironment::default()` emits nothing because neither
    // container nor virtualization flags are set).
    let runtime_exporter = RuntimeMetricExporter::new(inputs.runtime_environment);
    runtime_exporter.export_into(&mut builder);

    // Export chassis metrics
    if !inputs.chassis_info.is_empty() {
        let chassis_exporter = ChassisMetricExporter::new(inputs.chassis_info);
        chassis_exporter.export_into(&mut builder);
    }

    // Export vGPU metrics (NVIDIA vGPU hosts only; silent no-op otherwise).
    if !inputs.vgpu_info.is_empty() {
        let vgpu_exporter = VgpuMetricExporter::new(inputs.vgpu_info);
        vgpu_exporter.export_into(&mut builder);
    }

    // Export MIG metrics (NVIDIA datacenter GPUs with MIG enabled; silent
    // no-op on consumer cards, pre-Ampere GPUs, and non-MIG hosts).
    if !inputs.mig_info.is_empty() {
        let mig_exporter = MigMetricExporter::new(inputs.mig_info);
        mig_exporter.export_into(&mut builder);
    }

    // Export extended hardware details (issue #132): NUMA node id, GSP
    // firmware mode + version, NvLink remote device types, optional GPM
    // gauges. The exporter self-filters to NVIDIA GPUs that populated at
    // least one of the new fields so non-NVIDIA and older-driver paths
    // stay silent in the `/metrics` output.
    if !inputs.gpu_info.is_empty() {
        let hw_exporter = HardwareMetricExporter::new(inputs.gpu_info);
        hw_exporter.export_into(&mut builder);
    }

    // Export the energy counter (issue #191). Self-filters to non-empty
    // integrators, so hosts that never reported power (no EnergyKey
    // recorded yet) contribute no output.
    if let Some(integrator) = inputs.energy_integrator {
        // A counter that stands still because its section failed would read
        // as "no power drawn", so it goes with the section's other series.
        // Chassis power that is the GPU total goes with the GPUs.
        let failed = |section| inputs.collection.is_some_and(|c| c.section_failed(section));
        let failed = [
            (EnergyScope::Gpu, failed("gpu")),
            (EnergyScope::Cpu, failed("cpu")),
            (
                EnergyScope::Chassis,
                failed("chassis") || (failed("gpu") && no_chassis_power(inputs.chassis_info)),
            ),
        ]
        .into_iter()
        .filter_map(|(scope, failed)| failed.then_some(scope))
        .collect();
        let energy_exporter =
            EnergyMetricExporter::new(integrator, inputs.gpu_info).without_scopes(failed);
        energy_exporter.export_into(&mut builder);
    }

    builder.build()
}

/// The `/metrics` body once collection has stalled or ended (issue #572).
///
/// It has no device series: Prometheus then marks them stale instead of
/// extending readings that nothing updates any more. The collection families
/// stay, so an alert on the age of the last cycle keeps working.
pub fn render_stale_body(stats: &CollectionStats) -> String {
    let mut builder = MetricBuilder::new();
    ExporterStatusMetricExporter::new(false, Some(stats)).export_into(&mut builder);
    builder.build()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_inputs(env: &RuntimeEnvironment, ready: bool) -> MetricsRenderInputs<'_> {
        MetricsRenderInputs {
            gpu_info: &[],
            process_info: &[],
            cpu_info: &[],
            memory_info: &[],
            storage_info: &[],
            runtime_environment: env,
            chassis_info: &[],
            vgpu_info: &[],
            mig_info: &[],
            energy_integrator: None,
            ready,
            collection: None,
        }
    }

    /// Supersedes the former `empty_inputs_render_empty_string`, which
    /// asserted the exact behaviour issue #324 removed: an all-empty
    /// input set used to render zero bytes, so a scrape landing before
    /// the first collection cycle was indistinguishable from a scrape of
    /// a host with no devices. The baseline families are now the floor.
    #[test]
    fn empty_inputs_still_render_the_baseline() {
        let env = RuntimeEnvironment::default();
        let rendered = render_prometheus_exposition(&empty_inputs(&env, false));
        assert!(
            !rendered.is_empty(),
            "the exposition must never be byte-empty (issue #324)"
        );
        assert!(rendered.contains("all_smi_up{"), "{rendered}");
        assert!(rendered.contains("all_smi_build_info{"), "{rendered}");
    }

    /// Nothing but the baseline: with every device slice empty, the
    /// self-filtering exporters must still contribute nothing, so the
    /// added floor cannot be hiding a regression that made some other
    /// family unconditional.
    #[test]
    fn empty_inputs_render_only_the_baseline_families() {
        let env = RuntimeEnvironment::default();
        let rendered = render_prometheus_exposition(&empty_inputs(&env, false));
        for line in rendered.lines().filter(|l| !l.starts_with('#')) {
            assert!(
                line.starts_with("all_smi_up{") || line.starts_with("all_smi_build_info{"),
                "unexpected sample from an empty input set: {line}"
            );
        }
    }

    /// The pre-first-collection window is observable in-band, without
    /// timing the scrape.
    #[test]
    fn ready_flag_drives_the_up_gauge() {
        let env = RuntimeEnvironment::default();
        for (ready, expected) in [(false, " 0"), (true, " 1")] {
            let rendered = render_prometheus_exposition(&empty_inputs(&env, ready));
            let up_line = rendered
                .lines()
                .find(|l| l.starts_with("all_smi_up{"))
                .expect("all_smi_up sample line");
            assert!(
                up_line.ends_with(expected),
                "ready={ready} should render all_smi_up{expected}, got {up_line}"
            );
        }
    }

    /// Issue #433: the AMD live readings reach `/metrics` — the production
    /// renderer — as dedicated series, fed by the shared writer rather than
    /// by hand-built detail literals. The plugin itself is Linux-only, but
    /// the export path it feeds is cross-platform, so this runs everywhere.
    #[test]
    fn an_amd_shaped_row_renders_the_volatile_detail_series() {
        use crate::device::readers::detail_keys;
        use std::collections::HashMap;

        let mut gpu = GpuInfo {
            uuid: "GPU-0000:03:00.0".to_string(),
            time: String::new(),
            name: "AMD Radeon RX 7900 XTX".to_string(),
            device_type: "GPU".to_string(),
            host_id: "node-1".to_string(),
            hostname: "node-1".to_string(),
            instance: "node-1".to_string(),
            utilization: 12.0,
            ane_utilization: 0.0,
            dla_utilization: None,
            tensorcore_utilization: None,
            temperature: 48,
            used_memory: 1024,
            total_memory: 24576,
            frequency: 500,
            power_consumption: 18.0,
            gpu_core_count: None,
            temperature_threshold_slowdown: None,
            temperature_threshold_shutdown: None,
            temperature_threshold_max_operating: None,
            temperature_threshold_acoustic: None,
            performance_state: None,
            fan_speed_rpm: Some(700),
            numa_node_id: None,
            gsp_firmware_mode: None,
            gsp_firmware_version: None,
            nvlink_remote_devices: Vec::new(),
            gpm_metrics: None,
            detail: HashMap::new(),
        };
        detail_keys::insert_pcie_details(&mut gpu.detail, Some(4), Some(16), None, None);
        gpu.detail.insert(
            detail_keys::CLOCK_MEMORY_CURRENT_DETAIL_KEY.to_string(),
            "1249".to_string(),
        );

        let env = RuntimeEnvironment::default();
        let gpu_info = [gpu];
        let inputs = MetricsRenderInputs {
            gpu_info: &gpu_info,
            ..empty_inputs(&env, true)
        };
        let rendered = render_prometheus_exposition(&inputs);

        let gen_gauge = rendered
            .lines()
            .find(|l| l.starts_with("all_smi_gpu_pcie_gen_current{"))
            .unwrap_or_else(|| panic!("gen gauge missing:\n{rendered}"));
        assert!(
            gen_gauge.ends_with(" 4"),
            "expected a bare 4 sample, got {gen_gauge}"
        );
        let width_gauge = rendered
            .lines()
            .find(|l| l.starts_with("all_smi_gpu_pcie_width_current{"))
            .unwrap_or_else(|| panic!("width gauge missing:\n{rendered}"));
        assert!(
            width_gauge.ends_with(" 16"),
            "expected a bare 16 sample, got {width_gauge}"
        );
        let mclk_gauge = rendered
            .lines()
            .find(|l| l.starts_with("all_smi_gpu_clock_memory_current_mhz{"))
            .unwrap_or_else(|| panic!("memory clock gauge missing:\n{rendered}"));
        assert!(
            mclk_gauge.ends_with(" 1249"),
            "expected 1249 MHz, got {mclk_gauge}"
        );
        for gauge in [gen_gauge, width_gauge, mclk_gauge] {
            for label in ["gpu=\"", "instance=\"", "gpu_uuid=\"", "gpu_index=\""] {
                assert!(gauge.contains(label), "{label} missing from {gauge}");
            }
        }
    }
}
