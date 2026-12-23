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

//! Unit tests for the PMP histogram estimator (issue #549), on histograms
//! captured from an M5 Max and an M6.

use super::*;

const M5_MAX_HISTOGRAM: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/ioreport/m5_max_pmp_histogram.tsv"
));
const M5_MAX_WINDOW_NS: u64 = 2_019_788_958;

const M6_HISTOGRAM: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/ioreport/m6_pmp_histogram.tsv"
));
const M6_WINDOW_NS: u64 = 2_018_598_667;

const T0: u64 = 1_000_000_000_000;
const SEC: u64 = 1_000_000_000;

fn histogram(group: &str, channel: &str, states: &[(&str, i64)]) -> HistogramObservation {
    HistogramObservation {
        group: group.to_string(),
        channel: channel.to_string(),
        states: states.iter().map(|(l, n)| (l.to_string(), *n)).collect(),
    }
}

/// The fixture's two samples.
fn capture(tsv: &str) -> [Vec<HistogramObservation>; 2] {
    let mut samples = [Vec::new(), Vec::new()];
    for line in tsv.lines().filter(|line| !line.starts_with('#')) {
        let fields: Vec<&str> = line.split('\t').collect();
        let [group, channel, state, before, after] = fields[..] else {
            panic!("unexpected fixture line: {line}");
        };
        for (sample, count) in samples.iter_mut().zip([before, after]) {
            let known = sample
                .last()
                .is_some_and(|h: &HistogramObservation| h.group == group && h.channel == channel);
            if !known {
                sample.push(histogram(group, channel, &[]));
            }
            let count = count.parse().expect("integer count");
            let current = sample.last_mut().expect("just pushed");
            current.states.push((state.to_string(), count));
        }
    }
    samples
}

/// Watts for one window between two samples.
fn estimate(
    window_ns: u64,
    before: Vec<HistogramObservation>,
    after: Vec<HistogramObservation>,
) -> Option<f64> {
    let mut tracker = PmpTracker::default();
    tracker.observe_sample(T0, before);
    assert_eq!(tracker.watts(), None, "one sample is not a window");
    tracker.observe_sample(T0 + window_ns, after);
    tracker.watts()
}

/// One cluster with 2 W buckets, before and after a window.
fn cluster(first: i64, second: i64) -> Vec<HistogramObservation> {
    vec![histogram(
        "PMP",
        "PACC0",
        &[("   2W", first), ("   4W", second)],
    )]
}

fn assert_close(actual: Option<f64>, expected: f64) {
    let actual = actual.expect("a reading");
    assert!(
        (actual - expected).abs() < 1e-3,
        "{actual} W, not {expected} W"
    );
}

#[test]
fn recorded_channel_names_select_the_cpu_clusters() {
    // M4 and M6, M5 Max, and M5 Ultra, each with a ` SRAM` twin.
    for name in [
        "EACC0", "PACC0", "MACC0", "MACC1", "PACC", "MACC2", "MACC3", "PACC1",
    ] {
        assert!(is_cpu_cluster_channel(name), "{name}");
        assert!(
            is_cpu_cluster_channel(&format!("{name} SRAM")),
            "{name} SRAM"
        );
    }
    for name in [
        "AGX",
        "AGX SRAM",
        "AGX AFR",
        "",
        "SRAM",
        " SRAM",
        "ACC0",
        "PACC0 AFR",
        "PACCX",
        "PACC0 SRAM SRAM",
        "XPACC0",
    ] {
        assert!(!is_cpu_cluster_channel(name), "{name:?}");
    }
}

#[test]
fn bucket_names_parse_as_upper_bounds_in_watts() {
    assert_eq!(parse_bucket_watts("  0.250W"), Some(0.25));
    assert_eq!(parse_bucket_watts("  64W"), Some(64.0));
    for bad in [
        "", "W", "2", "2mW", "-2W", "0W", "NaNW", "infW", "IDLE", "2W 4W",
    ] {
        assert_eq!(parse_bucket_watts(bad), None, "{bad:?}");
    }
}

/// Expected values are worked out from the fixture independently of this
/// code: per channel, ticks times bucket midpoint over the full tick count.
#[test]
fn recorded_histograms_give_the_loaded_package_power() {
    let [before, after] = capture(M5_MAX_HISTOGRAM);
    assert_eq!(before.len(), 6);
    assert!(before.iter().all(|h| h.states.len() == 32));
    assert_close(estimate(M5_MAX_WINDOW_NS, before, after), 23.371);

    let [before, after] = capture(M6_HISTOGRAM);
    assert_eq!(before.len(), 4);
    assert_close(estimate(M6_WINDOW_NS, before, after), 17.954);
}

#[test]
fn missing_ticks_are_time_at_zero_watts() {
    // A quarter of the window in the 2 to 4 W bucket, powered down otherwise.
    let watts = estimate(4 * SEC, cluster(100, 200), cluster(100, 200 + 4390));
    assert_close(watts, 0.75);
}

#[test]
fn extra_ticks_do_not_push_the_mean_above_the_buckets() {
    let watts = estimate(SEC, cluster(0, 0), cluster(0, 6000));
    assert_close(watts, 3.0);
}

#[test]
fn a_window_without_any_tick_has_no_reading() {
    assert_eq!(estimate(SEC, cluster(7, 9), cluster(7, 9)), None);
}

#[test]
fn a_counter_reset_drops_one_window() {
    let mut tracker = PmpTracker::default();
    tracker.observe_sample(T0, cluster(0, 10_000));
    tracker.observe_sample(T0 + SEC, cluster(0, 5));
    assert_eq!(tracker.watts(), None);
    tracker.observe_sample(T0 + 2 * SEC, cluster(0, 4395));
    assert_close(tracker.watts(), 3.0);
}

#[test]
fn windows_too_short_to_time_keep_the_baseline_and_the_reading() {
    let mut tracker = PmpTracker::default();
    tracker.observe_sample(T0, cluster(0, 0));
    tracker.observe_sample(T0, cluster(0, 1));
    assert_eq!(tracker.watts(), None, "zero elapsed time");
    tracker.observe_sample(T0 + SEC, cluster(0, 4390));
    assert_close(tracker.watts(), 3.0);
    tracker.observe_sample(T0 + SEC + 10_000_000, cluster(44, 4390));
    assert_close(tracker.watts(), 3.0);
    // An observation time that runs backwards is no window either.
    tracker.observe_sample(T0, cluster(9_000, 4390));
    assert_close(tracker.watts(), 3.0);
}

/// Anything that cannot be read completely gives no reading, because a sum
/// missing a cluster would pass for a lower CPU power.
#[test]
fn unreadable_or_incomplete_samples_have_no_reading() {
    let bad = |states: &[(&str, i64)]| {
        let mut sample = cluster(0, 4390);
        sample.push(histogram("PMP", "EACC0", states));
        sample
    };
    for states in [
        &[][..],
        &[("IDLE", 1)],
        &[("  2W", 1), ("  2W", 1)],
        &[("  4W", 1), ("  2W", 1)],
    ] {
        assert_eq!(estimate(SEC, bad(states), bad(states)), None, "{states:?}");
    }
    // A cluster that disappears, and a sample that failed.
    let whole = bad(&[("  2W", 5)]);
    assert_eq!(estimate(SEC, whole.clone(), cluster(0, 9_000)), None);
    assert_eq!(estimate(SEC, whole, Vec::new()), None);
    // Unrelated channels do not matter, whatever they are called.
    let mut with_gpu = cluster(0, 0);
    with_gpu.push(histogram("PMP", "AGX", &[("junk", 1)]));
    assert_close(estimate(SEC, with_gpu, cluster(0, 4390)), 3.0);
}

/// `PMP0` and `PMP1` may use one channel name each, and one group may repeat
/// it. Every one counts, against its own baseline.
#[test]
fn equally_named_channels_are_summed_not_mixed() {
    let three = |a, b, c| {
        vec![
            histogram("PMP0", "PACC0", &[("  2W", a)]),
            histogram("PMP1", "PACC0", &[("  2W", b)]),
            histogram("PMP1", "PACC0", &[("  2W", c)]),
        ]
    };
    let watts = estimate(SEC, three(0, 50_000, 900), three(4390, 54_390, 900 + 4390));
    assert_close(watts, 3.0);
}

#[test]
fn reset_forgets_the_time_in_between() {
    let mut tracker = PmpTracker::default();
    tracker.observe_sample(T0, cluster(0, 0));
    tracker.observe_sample(T0 + SEC, cluster(0, 4390));
    tracker.reset();
    assert_eq!(tracker.watts(), None);
    tracker.observe_sample(T0 + 60 * SEC, cluster(4390, 4390));
    assert_eq!(tracker.watts(), None);
    tracker.observe_sample(T0 + 61 * SEC, cluster(2 * 4390, 4390));
    assert_close(tracker.watts(), 1.0);
}

#[test]
fn the_energy_model_wins_while_it_has_a_reading() {
    use CpuPowerSource::*;
    assert_eq!(
        select_cpu_power(Some(5.0), Some(6.0)),
        Some((5.0, EnergyModel))
    );
    assert_eq!(select_cpu_power(Some(0.0), None), Some((0.0, EnergyModel)));
    assert_eq!(select_cpu_power(None, Some(6.0)), Some((6.0, PmpHistogram)));
    assert_eq!(select_cpu_power(None, None), None);
}
