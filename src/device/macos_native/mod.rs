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

//! Native macOS APIs for Apple Silicon metrics collection
//!
//! This module provides native macOS API bindings that replace the external
//! `powermetrics` command for collecting Apple Silicon hardware metrics.
//!
//! ## Key Benefits
//! - No sudo required - IOReport API works without root privileges
//! - Faster collection - Direct API calls vs spawning external process
//! - More stable - No process management needed
//! - Additional metrics - System Power (PSTR), actual temperature values
//!
//! ## Modules
//! - `ioreport`: IOReport API for power and residency metrics
//! - `energy`: Energy Model channel classification and per-channel power
//! - `pmp`: CPU power from the PMP energy histograms, the source used when the
//!   Energy Model CPU counters are not being published
//! - `smc`: Apple SMC for temperature and system power metrics
//! - `thermal`: NSProcessInfo thermal state binding
//! - `manager`: Unified manager for native metrics collection

mod energy;
mod ioreport;
mod metrics;
mod pmp;
mod thermal;

pub mod manager;

// Public so the Intel Mac readers can talk to the SMC directly. They cannot go
// through `manager`, which requires IOReport and therefore Apple Silicon.
pub mod smc;

// Public so the Intel Mac chassis reader can read thermal pressure without the
// native metrics manager. NSProcessInfo.thermalState is architecture-agnostic.
pub use thermal::get_thermal_state;

// Named by the readers that turn a collection into their own rows.
pub(crate) use metrics::NativeMetricsData;

// Re-export public types for use by apple_silicon_native reader and main
pub use manager::{
    CollectionTimings, NativeMetricsManager, acquire_native_metrics_manager,
    get_native_metrics_manager, initialize_native_metrics_manager, release_native_metrics_manager,
    shutdown_native_metrics_manager,
};

/// Builds collections for the readers' tests.
#[cfg(test)]
pub(crate) mod testing {
    use super::energy::package_power;
    use super::ioreport::IOReportMetrics;
    use super::{NativeMetricsData, smc::SMCMetrics, thermal::ThermalState};

    /// A collection whose power rails are the given watts, assembled the way
    /// the manager does it.
    pub(crate) fn native_data(
        cpu: Option<f64>,
        gpu: Option<f64>,
        ane: Option<f64>,
    ) -> NativeMetricsData {
        let ioreport = IOReportMetrics {
            cpu_power: cpu,
            gpu_power: gpu,
            ane_power: ane,
            package_power: package_power(cpu, gpu, ane),
            ..IOReportMetrics::default()
        };
        NativeMetricsData::from_components(ioreport, SMCMetrics::default(), ThermalState::Nominal)
    }
}
