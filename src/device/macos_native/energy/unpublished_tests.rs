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

//! Unit tests for counters nobody is publishing (issue #549). Values and
//! stamp ages are the ones measured on an M4 and an M1 Ultra.

use super::tests::{MS, assert_watts, obs};
use super::*;

const SEC: u64 = 1_000 * MS;
const T0: u64 = 2_000 * SEC;

fn cpu(value: i64, stamp_ns: u64) -> EnergyObservation {
    obs("CPU Energy", "mJ", value, Some(stamp_ns))
}

fn die0(value: i64, stamp_ns: u64) -> EnergyObservation {
    obs("DIE_0_CPU Energy", "mJ", value, Some(stamp_ns))
}

/// A tracker whose counter published 4 W every 2 s, last at `T0`.
fn live_tracker() -> EnergyTracker {
    let mut tracker = EnergyTracker::default();
    tracker.observe_sample(T0 - 2 * SEC, [cpu(1_000, T0 - 2 * SEC)]);
    tracker.observe_sample(T0, [cpu(9_000, T0)]);
    assert_watts(tracker.readings().cpu, 4.0);
    assert!(!tracker.cpu_rail_is_quiet());
    tracker
}

/// The M4 case: a large cumulative value whose stamp was 915 s old when it
/// was first read. Quiet from the first sample and never 0 W. ANE and DRAM
/// freeze with it; the GPU, stamped by its own driver, keeps reading.
#[test]
fn a_counter_frozen_from_the_first_sample_has_no_reading() {
    let stamp = T0 - 915 * SEC;
    let mut tracker = EnergyTracker::default();
    for tick in 0..60u64 {
        let now = T0 + tick * SEC;
        tracker.observe_sample(
            now,
            [
                cpu(139_095_658, stamp),
                obs("ANE0", "mJ", 77_000, Some(stamp)),
                obs("DRAM0", "mJ", 88_000, Some(stamp)),
                obs("GPU Energy", "nJ", tick as i64 * 2_000_000_000, Some(now)),
            ],
        );
        let readings = tracker.readings();
        assert_eq!(readings.cpu, None, "tick {tick}");
        assert_eq!(readings.ane, None);
        assert_eq!(readings.dram, None);
        assert_eq!(readings.package(), None);
        assert!(tracker.cpu_rail_is_quiet(), "tick {tick}");
        assert_watts(readings.gpu, if tick == 0 { 0.0 } else { 2.0 });
    }
}

/// The M6 case: no CPU channel in the group at all.
#[test]
fn a_missing_cpu_channel_is_quiet_and_has_no_reading() {
    let mut tracker = EnergyTracker::default();
    tracker.observe_sample(T0, [obs("GPU Energy", "nJ", 5, Some(T0))]);
    assert_eq!(tracker.readings().cpu, None);
    assert_eq!(tracker.readings().gpu, Some(0.0));
    assert!(tracker.cpu_rail_is_quiet());
}

/// A live counter waiting for its first span has no reading, but that is not
/// a reason to open another source.
#[test]
fn startup_on_a_live_counter_is_pending_not_quiet() {
    let mut tracker = EnergyTracker::default();
    tracker.observe_sample(T0, [cpu(1_000, T0 - SEC)]);
    tracker.observe_sample(T0 + SEC, [cpu(1_000, T0 - SEC)]);
    assert_eq!(tracker.readings().cpu, None);
    assert!(!tracker.cpu_rail_is_quiet());
    tracker.observe_sample(T0 + 2 * SEC, [cpu(9_000, T0 + SEC)]);
    assert_watts(tracker.readings().cpu, 4.0);
}

/// Freezing mid-run: held, then quiet from 5 s so another source can warm up,
/// then expired after 10 s.
#[test]
fn a_counter_freezing_mid_run_is_held_then_expires() {
    let mut tracker = live_tracker();
    for second in 1..=20u64 {
        tracker.observe_sample(T0 + second * SEC, [cpu(9_000, T0)]);
        let reading = tracker.readings().cpu;
        assert_eq!(reading.is_some(), second <= 10, "{second} s after the stop");
        assert_eq!(tracker.cpu_rail_is_quiet(), second > 5, "{second} s");
    }
}

/// Recorded on an M1 Ultra whose counters were stopped for about 60 s and
/// started again: the first publication carried the gap's 891922 mJ, about
/// 14 W averaged over 64 s. That says nothing about the present.
#[test]
fn an_isolated_late_publication_is_not_a_current_reading() {
    let mut tracker = EnergyTracker::default();
    let frozen = 839_119_616;
    tracker.observe_sample(T0 - 2 * SEC, [die0(frozen - 20_000, T0 - 2 * SEC)]);
    tracker.observe_sample(T0, [die0(frozen, T0)]);
    assert_watts(tracker.readings().cpu, 10.0);
    for tick in 1..=12u64 {
        tracker.observe_sample(T0 + tick * 5 * SEC, [die0(frozen, T0)]);
    }
    assert_eq!(tracker.readings().cpu, None);

    let late = T0 + 64 * SEC;
    tracker.observe_sample(late + 1_100 * MS, [die0(frozen + 891_922, late)]);
    assert_eq!(tracker.readings().cpu, None, "a 64 s average");
    assert!(
        tracker.cpu_rail_is_quiet(),
        "one publication is no recovery"
    );

    // Nothing follows: still no reading.
    let mut alone = EnergyTracker::default();
    alone.observe_sample(T0, [die0(frozen, T0 - 900 * SEC)]);
    alone.observe_sample(T0 + SEC, [die0(frozen + 891_922, T0 + SEC)]);
    for tick in 2..=30u64 {
        alone.observe_sample(T0 + tick * SEC, [die0(frozen + 891_922, T0 + SEC)]);
        assert_eq!(alone.readings().cpu, None, "tick {tick}");
        assert!(alone.cpu_rail_is_quiet());
    }

    // The normal cadence follows: the next span is current, and the gap's
    // energy is not in it.
    tracker.observe_sample(
        late + 3_100 * MS,
        [die0(frozen + 891_922 + 30_000, late + 2 * SEC)],
    );
    assert_watts(tracker.readings().cpu, 15.0);
    assert!(!tracker.cpu_rail_is_quiet());
}

/// Publications can go unseen between slow polls. A healthy counter polled
/// every 60 s closes 60 s spans, and those are the poll window's average.
#[test]
fn slow_polling_of_a_live_counter_still_reads() {
    let mut tracker = EnergyTracker::default();
    for poll in 0..5u64 {
        let stamp = T0 + poll * 60 * SEC - (poll % 2) * SEC;
        tracker.observe_sample(
            T0 + poll * 60 * SEC,
            [cpu(((stamp - T0) / MS) as i64 * 7, stamp)],
        );
        assert!(!tracker.cpu_rail_is_quiet(), "poll {poll}");
        if poll > 0 {
            assert_watts(tracker.readings().cpu, 7.0);
        }
    }
}

/// A driver that keeps stamping a CPU counter it no longer fills. The CPU
/// taking the sample draws power, so that is no reading, and another source is
/// needed. For the ANE the same spans are an idle block at 0 W.
#[test]
fn a_cpu_counter_stamped_without_moving_has_no_reading() {
    let mut tracker = EnergyTracker::default();
    for tick in 0..5u64 {
        let now = T0 + tick * 2 * SEC;
        tracker.observe_sample(now, [cpu(9_000, now), obs("ANE0", "mJ", 7, Some(now))]);
        assert_eq!(tracker.readings().cpu, None, "tick {tick}");
        assert_eq!(tracker.cpu_rail_is_quiet(), tick > 0, "tick {tick}");
    }
    assert_watts(tracker.readings().ane, 0.0);

    // It moves again: the first span with energy is a reading.
    let now = T0 + 10 * SEC;
    tracker.observe_sample(now, [cpu(17_000, now)]);
    assert_watts(tracker.readings().cpu, 4.0);
    assert!(!tracker.cpu_rail_is_quiet());

    // One idle die of two is still a sum.
    let mut dies = EnergyTracker::default();
    for tick in 0..2u64 {
        let now = T0 + tick * 2 * SEC;
        let die1 = obs("DIE_1_CPU Energy", "mJ", 5, Some(now));
        dies.observe_sample(now, [die0(tick as i64 * 8_000, now), die1]);
    }
    assert_watts(dies.readings().cpu, 4.0);
    assert!(!dies.cpu_rail_is_quiet());
}

/// The ~2 s cadence, including split publications whose tail lands 0.05 ms
/// later, must neither lose the reading nor call the rail quiet.
#[test]
fn the_normal_cadence_does_not_flap() {
    let mut tracker = EnergyTracker::default();
    let mut published = (0, T0);
    for tick in 0..600u64 {
        let now = T0 + tick * 100 * MS;
        let batch = tick / 22;
        if tick % 22 == 0 {
            published = (batch as i64 * 11_000, now);
        } else if tick % 22 == 1 && batch % 3 == 0 {
            published.1 = T0 + batch * 2_200 * MS + 50_000;
        }
        tracker.observe_sample(now, [cpu(published.0, published.1)]);
        assert!(!tracker.cpu_rail_is_quiet(), "tick {tick}");
        assert_eq!(tracker.readings().cpu.is_some(), tick >= 22, "tick {tick}");
    }
}

/// A two-die sum with one die unread would be one die's power.
#[test]
fn one_frozen_die_leaves_the_whole_rail_without_a_reading() {
    let mut tracker = EnergyTracker::default();
    for tick in 0..3u64 {
        let now = T0 + tick * 2 * SEC;
        let die1 = obs("DIE_1_CPU Energy", "mJ", 5, Some(T0 - 900 * SEC));
        tracker.observe_sample(now, [die0(tick as i64 * 8_000, now), die1]);
    }
    assert_eq!(tracker.readings().cpu, None);
    assert!(tracker.cpu_rail_is_quiet());
}

/// Without `GPU Energy` the GPU rail falls back to mJ channels, which freeze.
#[test]
fn a_frozen_gpu_fallback_has_no_reading() {
    let mut tracker = EnergyTracker::default();
    for tick in 0..3u64 {
        let gpu = obs("GPU0", "mJ", 9_000, Some(T0 - 900 * SEC));
        tracker.observe_sample(T0 + tick * SEC, [gpu]);
    }
    assert_eq!(tracker.readings().gpu, None);
}

#[test]
fn the_package_needs_cpu_and_gpu_but_not_ane() {
    assert_eq!(package_power(Some(5.0), Some(2.0), Some(1.0)), Some(8.0));
    assert_eq!(package_power(Some(5.0), Some(2.0), None), Some(7.0));
    assert_eq!(package_power(None, Some(2.0), Some(1.0)), None);
    assert_eq!(package_power(Some(5.0), None, Some(1.0)), None);
}
