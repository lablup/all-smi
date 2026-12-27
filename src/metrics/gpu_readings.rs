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

//! Aggregations over GPU fields that can be absent (issue #325).
//!
//! `GpuInfo`'s live metric fields are plain numbers carrying an
//! out-of-range "no reading" encoding rather than `Option`, because roughly
//! sixty call sites consume them as numbers (see
//! [`crate::device::types::GPU_METRIC_UNAVAILABLE`]). The cost of that choice
//! is that every *aggregation* has to skip the non-readings explicitly, or it
//! averages a sentinel into a real number and produces a plausible-looking
//! lie: a two-GPU host where one card stopped reporting would show half its
//! real mean utilization, and summing a `-1.0` into an energy accumulator
//! integrates negative joules.
//!
//! These helpers are the one place that skipping happens, so the TUI
//! dashboard, the header, the sparkline panel, the snapshot writer and the
//! Prometheus-side aggregator cannot each get it subtly different.
//!
//! Every function here treats "nobody reported" as `None` (or `0.0` for the
//! sums, where an empty sum genuinely is zero) rather than inventing a value.

use crate::device::types::APPLE_SILICON_PLATFORM;
use crate::device::{ChassisInfo, GpuInfo};

/// Sum of the GPU power readings that are actually present, in watts.
///
/// GPUs with no power rail reading contribute nothing instead of dragging
/// the total negative. An empty input, or an input where nothing reported,
/// sums to `0.0` — which is the correct total power of zero reporting rails
/// and matches what callers previously did for an empty GPU list.
pub fn total_power_watts(gpus: &[GpuInfo]) -> f64 {
    gpus.iter()
        .filter_map(GpuInfo::power_consumption_reading)
        .sum()
}

/// Whether any row is an Apple Silicon GPU.
pub fn has_apple_silicon(gpus: &[GpuInfo]) -> bool {
    gpus.iter().any(|gpu| {
        gpu.detail
            .get("architecture")
            .is_some_and(|arch| arch == APPLE_SILICON_PLATFORM)
    })
}

/// Power of this host's package in watts, as the local header and the
/// `Pkg Power` row show it.
///
/// On Apple Silicon it is the reader's CPU + GPU + ANE total, and `None` when
/// that has no reading: GPU power alone would pass for a much lower package
/// power (issue #549). Elsewhere it is the sum of the GPU readings, and `None`
/// when there are GPUs but none has one, such as an AMD APU on Windows
/// (issue #550).
pub fn package_power_watts(gpus: &[GpuInfo]) -> Option<f64> {
    if !has_apple_silicon(gpus) {
        let unread = !gpus.is_empty()
            && gpus
                .iter()
                .all(|gpu| gpu.power_consumption_reading().is_none());
        return (!unread).then(|| total_power_watts(gpus));
    }
    gpus.iter().find_map(combined_power_watts)
}

/// The CPU + GPU + ANE total an Apple Silicon row carries, in watts.
///
/// The text can come from another host or from a recording, so anything that
/// is not a power is no reading.
fn combined_power_watts(gpu: &GpuInfo) -> Option<f64> {
    let mw: f64 = gpu.detail.get("combined_power_mw")?.parse().ok()?;
    (mw.is_finite() && mw >= 0.0).then_some(mw / 1000.0)
}

/// The one power figure of a view: this host's package locally, the cluster's
/// total otherwise. `None` when the local package has no reading.
///
/// A cluster adds up its rows, each at its package total when it carries one
/// and at its GPU power otherwise. Rows scraped from a remote Apple Silicon
/// endpoint carry none; those collected over SSH and those of a replayed
/// local recording do.
pub fn view_power_watts(gpus: &[GpuInfo], is_local_mode: bool) -> Option<f64> {
    if is_local_mode {
        return package_power_watts(gpus);
    }
    let watts = |gpu| combined_power_watts(gpu).or_else(|| gpu.power_consumption_reading());
    Some(gpus.iter().filter_map(watts).sum())
}

/// Use the GPUs' total power as the chassis power when the chassis reader
/// reported none.
///
/// Not on Apple Silicon: its reader measures the package itself, so an absent
/// total means the CPU could not be read, and filling in the GPU's share
/// would report that as the whole (issue #549).
pub fn fill_chassis_power(chassis: &mut ChassisInfo, total_gpu_watts: f64) {
    let measures_package = chassis
        .detail
        .get("platform")
        .is_some_and(|platform| platform == APPLE_SILICON_PLATFORM);
    if chassis.total_power_watts.is_none() && !measures_package && total_gpu_watts > 0.0 {
        chassis.total_power_watts = Some(total_gpu_watts);
    }
}

/// Whether no row has a total power. While the GPUs give no answer, that
/// includes every chassis whose total [`fill_chassis_power`] would supply.
pub fn no_chassis_power(chassis: &[ChassisInfo]) -> bool {
    chassis.iter().all(|row| row.total_power_watts.is_none())
}

/// Mean power in watts across the GPUs that reported a power reading, or
/// `None` when none did.
///
/// Divides by the reporting rows, not by every row. A board that exposes
/// several devices reports its power on one of them (an ATOM Max card is
/// four dies and one power reading), so dividing by the device count would
/// understate the per-board figure by the dies-per-board factor.
pub fn mean_power_watts(gpus: &[GpuInfo]) -> Option<f64> {
    mean(gpus.iter().filter_map(GpuInfo::power_consumption_reading))
}

/// Mean utilization across the GPUs that reported one, or `None` when none
/// did.
pub fn mean_utilization(gpus: &[GpuInfo]) -> Option<f64> {
    mean(gpus.iter().filter_map(GpuInfo::utilization_reading))
}

/// Mean temperature in Celsius across the GPUs that reported one, or `None`
/// when no sensor answered on any device.
pub fn mean_temperature(gpus: &[GpuInfo]) -> Option<f64> {
    mean(
        gpus.iter()
            .filter_map(GpuInfo::temperature_reading)
            .map(f64::from),
    )
}

/// Sample standard deviation of the reported temperatures.
///
/// Returns `None` when fewer than two devices reported, since the sample
/// standard deviation is undefined there (the previous code divided by
/// `n - 1` and relied on a `total_gpus > 1` guard at every call site).
pub fn temperature_std_dev(gpus: &[GpuInfo]) -> Option<f64> {
    let temps: Vec<f64> = gpus
        .iter()
        .filter_map(GpuInfo::temperature_reading)
        .map(f64::from)
        .collect();
    if temps.len() < 2 {
        return None;
    }
    let mean = temps.iter().sum::<f64>() / temps.len() as f64;
    let variance = temps.iter().map(|t| (t - mean).powi(2)).sum::<f64>() / (temps.len() - 1) as f64;
    Some(variance.sqrt())
}

/// ANE power in watts for the first Apple Silicon row that reported one.
///
/// There is exactly one GPU row per Apple Silicon host, so "first that
/// reported" is "the one, if it reported".
pub fn first_ane_power_watts(gpus: &[GpuInfo]) -> Option<f64> {
    gpus.iter()
        .find_map(GpuInfo::ane_utilization_reading)
        .map(|mw| mw / 1000.0)
}

/// Mean DLA utilization (%) across the GPU rows that carry a DLA reading
/// (Jetson, RTX Spark N1X NPU; issue #459), or `None` when no row does.
pub fn mean_dla_utilization(gpus: &[GpuInfo]) -> Option<f64> {
    mean(
        gpus.iter()
            .filter_map(|gpu| gpu.dla_utilization)
            .filter(|u| u.is_finite() && *u >= 0.0),
    )
}

fn mean(values: impl Iterator<Item = f64>) -> Option<f64> {
    let mut count = 0usize;
    let mut sum = 0.0;
    for value in values {
        sum += value;
        count += 1;
    }
    (count > 0).then_some(sum / count as f64)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::device::types::GPU_METRIC_UNAVAILABLE;
    use std::collections::HashMap;

    fn gpu(utilization: f64, temperature: u32, power: f64) -> GpuInfo {
        GpuInfo {
            uuid: "GPU-1".to_string(),
            time: String::new(),
            name: "test".to_string(),
            device_type: "GPU".to_string(),
            host_id: "h".to_string(),
            hostname: "h".to_string(),
            instance: "h".to_string(),
            utilization,
            ane_utilization: GPU_METRIC_UNAVAILABLE,
            dla_utilization: None,
            tensorcore_utilization: None,
            temperature,
            used_memory: 0,
            total_memory: 0,
            frequency: 0,
            power_consumption: power,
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
            detail: HashMap::new(),
        }
    }

    fn unavailable() -> GpuInfo {
        gpu(GPU_METRIC_UNAVAILABLE, 0, GPU_METRIC_UNAVAILABLE)
    }

    #[test]
    fn absent_rows_are_skipped_not_counted_as_zero() {
        let gpus = vec![gpu(80.0, 70, 300.0), unavailable()];
        // The mean is over the one device that reported, not 40.0.
        assert_eq!(mean_utilization(&gpus), Some(80.0));
        assert_eq!(mean_temperature(&gpus), Some(70.0));
        assert_eq!(total_power_watts(&gpus), 300.0);
    }

    #[test]
    fn a_genuine_zero_still_counts() {
        let gpus = vec![gpu(0.0, 30, 0.0), gpu(100.0, 50, 200.0)];
        assert_eq!(mean_utilization(&gpus), Some(50.0));
        assert_eq!(mean_temperature(&gpus), Some(40.0));
        assert_eq!(total_power_watts(&gpus), 200.0);
    }

    #[test]
    fn nothing_reported_yields_none_rather_than_zero() {
        let gpus = vec![unavailable(), unavailable()];
        assert_eq!(mean_utilization(&gpus), None);
        assert_eq!(mean_temperature(&gpus), None);
        assert_eq!(temperature_std_dev(&gpus), None);
        assert_eq!(first_ane_power_watts(&gpus), None);
        // A sum over nothing is genuinely zero.
        assert_eq!(total_power_watts(&gpus), 0.0);
    }

    /// The row of an Apple Silicon GPU drawing 3 W, for other modules' tests
    /// too. The ANE has no reading.
    pub(crate) fn apple(combined_mw: Option<&str>) -> GpuInfo {
        let mut row = gpu(10.0, 40, 3.0);
        row.detail
            .insert("architecture".into(), APPLE_SILICON_PLATFORM.into());
        if let Some(mw) = combined_mw {
            row.detail.insert("combined_power_mw".into(), mw.into());
        }
        row
    }

    /// Issue #549: GPU power must not stand in for an unread package.
    #[test]
    fn package_power_is_absent_when_apple_silicon_has_no_total() {
        assert_eq!(package_power_watts(&[apple(Some("12500"))]), Some(12.5));
        assert_eq!(package_power_watts(&[apple(None)]), None);
        assert_eq!(package_power_watts(&[gpu(10.0, 40, 300.0)]), Some(300.0));
    }

    /// Issue #550: an AMD APU on Windows has no power reading, which is not
    /// 0 W. One reading GPU is enough for a total.
    #[test]
    fn package_power_is_absent_when_no_gpu_has_a_reading() {
        assert_eq!(package_power_watts(&[unavailable()]), None);
        assert_eq!(view_power_watts(&[unavailable()], true), None);
        assert_eq!(
            package_power_watts(&[unavailable(), gpu(10.0, 40, 300.0)]),
            Some(300.0)
        );
        assert_eq!(package_power_watts(&[gpu(0.0, 40, 0.0)]), Some(0.0));
        assert_eq!(package_power_watts(&[]), Some(0.0));
    }

    /// Only a cluster view may show GPU power for an Apple Silicon row, and a
    /// replayed local recording still shows the package it recorded.
    #[test]
    fn view_power_falls_back_to_gpu_power_only_for_a_cluster() {
        assert_eq!(view_power_watts(&[apple(None)], true), None);
        assert_eq!(view_power_watts(&[apple(None)], false), Some(3.0));
        for local in [true, false] {
            assert_eq!(view_power_watts(&[apple(Some("12500"))], local), Some(12.5));
            assert_eq!(
                view_power_watts(&[gpu(10.0, 40, 300.0)], local),
                Some(300.0)
            );
        }
    }

    /// One host's package is not the cluster's: rows collected over SSH carry
    /// their own totals, next to rows that only have GPU power.
    #[test]
    fn view_power_adds_up_every_row_of_a_cluster() {
        let cluster = [
            apple(Some("12500")),
            apple(Some("7500")),
            apple(None),
            gpu(10.0, 40, 300.0),
            unavailable(),
        ];
        assert_eq!(view_power_watts(&cluster, false), Some(323.0));
        assert_eq!(view_power_watts(&[], false), Some(0.0));
    }

    /// `detail` text from another host or a recording is not trusted.
    #[test]
    fn a_malformed_package_total_is_no_reading() {
        for text in ["NaN", "inf", "-5", "1e999", "12 W", ""] {
            let row = [apple(Some(text))];
            assert_eq!(package_power_watts(&row), None, "{text:?}");
            assert_eq!(view_power_watts(&row, false), Some(3.0), "{text:?}");
        }
    }

    #[test]
    fn chassis_power_is_filled_in_only_where_the_reader_measures_none() {
        let filled = |platform: Option<&str>, total| {
            let mut chassis = ChassisInfo {
                total_power_watts: total,
                ..ChassisInfo::default()
            };
            if let Some(platform) = platform {
                chassis.detail.insert("platform".into(), platform.into());
            }
            fill_chassis_power(&mut chassis, 300.0);
            chassis.total_power_watts
        };
        assert_eq!(filled(None, None), Some(300.0));
        assert_eq!(filled(None, Some(450.0)), Some(450.0));
        assert_eq!(filled(Some(APPLE_SILICON_PLATFORM), None), None);

        let mut idle = ChassisInfo::default();
        fill_chassis_power(&mut idle, 0.0);
        assert_eq!(idle.total_power_watts, None);
    }

    #[test]
    fn empty_input_is_handled() {
        assert_eq!(mean_utilization(&[]), None);
        assert_eq!(total_power_watts(&[]), 0.0);
        assert_eq!(mean_power_watts(&[]), None);
        assert_eq!(temperature_std_dev(&[]), None);
    }

    /// Issue #418: on an ATOM Max card only one of four dies carries the
    /// card's power. The mean is per reporting row, so it stays the
    /// per-card figure instead of a quarter of it.
    #[test]
    fn mean_power_is_over_reporting_rows_only() {
        let card = |power| gpu(0.0, 40, power);
        let gpus = vec![
            card(40.0),
            card(GPU_METRIC_UNAVAILABLE),
            card(GPU_METRIC_UNAVAILABLE),
            card(GPU_METRIC_UNAVAILABLE),
            card(44.0),
            card(GPU_METRIC_UNAVAILABLE),
        ];
        assert_eq!(total_power_watts(&gpus), 84.0);
        assert_eq!(mean_power_watts(&gpus), Some(42.0));

        // A genuine zero is a reading and counts toward the mean.
        assert_eq!(mean_power_watts(&[card(0.0), card(10.0)]), Some(5.0));
        // Nobody reported: no mean, not 0 W.
        assert_eq!(mean_power_watts(&[unavailable(), unavailable()]), None);
    }

    #[test]
    fn std_dev_needs_two_reporting_devices() {
        // Two devices present but only one reporting: undefined, not 0.
        let gpus = vec![gpu(10.0, 60, 5.0), unavailable()];
        assert_eq!(temperature_std_dev(&gpus), None);

        let gpus = vec![gpu(10.0, 60, 5.0), gpu(10.0, 70, 5.0)];
        let sd = temperature_std_dev(&gpus).expect("two readings");
        assert!((sd - 7.0710678).abs() < 1e-6, "got {sd}");
    }

    #[test]
    fn ane_power_converts_milliwatts_to_watts() {
        let mut g = gpu(1.0, 40, 1.0);
        g.ane_utilization = 2500.0;
        assert_eq!(first_ane_power_watts(&[g]), Some(2.5));
    }
}
