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

//! CPU power from the PMP energy histograms (issue #549)
//!
//! The second source for the CPU rail, used while the `Energy Model` CPU
//! counters are missing or not being published (see the `energy` module docs).
//! Like `energy`, this is the pure half: nothing here calls IOReport.
//! `ioreport::pmp_source` opens the channels and feeds the samples in.
//!
//! ## The channels
//!
//! Power management firmware publishes IOReport group `PMP` on single-die
//! chips and `PMP0` / `PMP1` on the larger ones, with subgroup `Energy`. Any
//! process may read it. Recorded so far:
//!
//! | chip | group | CPU cluster channels | bucket width (core, SRAM) |
//! |---|---|---|---|
//! | M4, M6 | `PMP` | `EACC0`, `PACC0` | E 0.250 W, 0.062 W; P 1 W, 0.125 W |
//! | M5 Max | `PMP0` | `MACC0`, `MACC1`, `PACC` | 2 W, 0.250 W |
//! | M5 Ultra | `PMP0`, `PMP1` | `MACC0..3`, `PACC0`, `PACC1` | not recorded |
//!
//! Each cluster also has a ` SRAM` channel. `AGX`, `AGX SRAM`, and `AGX AFR`
//! are the GPU, which `GPU Energy` covers. M1 Ultra, M2 Max, and M3 Ultra have
//! no such subgroup, so they have no replacement source.
//!
//! ## The estimate
//!
//! A channel is a histogram of 32 power buckets. State names are the buckets'
//! upper bounds in watts (`  0.250W`), and a state's residency counts the
//! ticks spent in that bucket. A powered cluster accumulates 4379 to 4391
//! ticks per second on every chip measured; a powered-down one accumulates
//! none, so missing ticks are time at about 0 W. Hence, per channel:
//!
//! ```text
//! watts = sum(ticks * bucket midpoint) / (elapsed seconds * 4390)
//! ```
//!
//! Against a live `CPU Energy` on an M5 Max (macOS 27.3.1), in watts:
//!
//! | `CPU Energy` | 0.49 | 5.87 | 8.30 | 12.14 | 18.63 | 25.55 | 34.06 | 38.58 |
//! |---|---|---|---|---|---|---|---|---|
//! | estimate | 0.44 | 6.46 | 8.13 | 12.22 | 19.37 | 26.39 | 34.18 | 37.15 |
//!
//! On M4 and M6 no live counter was available to compare with, so the
//! estimate is unverified there. It rises with load, in watts with 0, 1, 2,
//! and 4 busy threads: 0.02, 5.8, 12.2, 15.6 on an M4 and 0.02, 6.0, 12.4,
//! 18.0 on an M6 (macOS 27.3.1 and 27.3). M4 Pro has not been measured.
//! The resolution is the bucket width, so a cluster that sits in one bucket
//! can be off by half of it.

/// Ticks per second a powered cluster accumulates.
const TICKS_PER_SECOND: f64 = 4390.0;

/// Shortest window turned into a reading, in nanoseconds: about 220 ticks.
/// Matches the residency delta's own minimum.
const MIN_WINDOW_NS: u64 = 50_000_000;

/// Highest bucket bound taken for a power, in watts. The widest histogram
/// recorded ends at 64 W; a label far beyond any CPU cluster is not a bound,
/// and one near `f64::MAX` would overflow the midpoint into a NaN reading.
const MAX_BUCKET_WATTS: f64 = 10_000.0;

/// Whether a `PMP*` / `Energy` channel is a CPU cluster or its SRAM.
///
/// Exact names of the recorded chips: `EACC`, `PACC`, or `MACC` with an
/// optional index and an optional ` SRAM`. This is also the subscription
/// filter, so a name nobody has recorded is neither read nor subscribed to.
pub(crate) fn is_cpu_cluster_channel(name: &str) -> bool {
    let cluster = name.strip_suffix(" SRAM").unwrap_or(name);
    ["EACC", "PACC", "MACC"].iter().any(|prefix| {
        cluster
            .strip_prefix(prefix)
            .is_some_and(|index| index.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// One histogram channel as read from a raw (non-delta) IOReport sample.
#[derive(Debug, Clone, PartialEq)]
pub struct HistogramObservation {
    pub group: String,
    pub channel: String,
    /// State name and cumulative residency, in state order.
    pub states: Vec<(String, i64)>,
}

/// Group, channel, and which of the equally named channels of that group this
/// is. Samples of one subscription list channels in one order, so the index
/// keeps repeated names apart instead of mixing their counts.
type ChannelKey = (String, String, usize);

/// A channel's cumulative counts next to the power each bucket stands for.
#[derive(Debug, Clone, PartialEq)]
struct Histogram {
    key: ChannelKey,
    /// Bucket midpoint in watts, and the cumulative count.
    buckets: Vec<(f64, i64)>,
}

/// A bucket's upper bound in watts from its state name, such as `  0.250W`.
fn parse_bucket_watts(label: &str) -> Option<f64> {
    let watts: f64 = label.trim().strip_suffix('W')?.trim_end().parse().ok()?;
    (watts > 0.0 && watts <= MAX_BUCKET_WATTS).then_some(watts)
}

/// Pair every state with its bucket midpoint. `None` when there are no states
/// or the names are not ascending power bounds.
fn parse_buckets(states: &[(String, i64)]) -> Option<Vec<(f64, i64)>> {
    let mut lower = 0.0;
    let mut buckets = Vec::with_capacity(states.len());
    for (label, count) in states {
        let upper = parse_bucket_watts(label)?;
        if upper <= lower {
            return None;
        }
        buckets.push(((lower + upper) / 2.0, *count));
        lower = upper;
    }
    (!buckets.is_empty()).then_some(buckets)
}

/// The CPU histograms of one sample. `None` when there are none, or when one
/// of them cannot be read: a sum missing a cluster would understate the CPU.
fn parse_sample(
    observations: impl IntoIterator<Item = HistogramObservation>,
) -> Option<Vec<Histogram>> {
    let mut histograms: Vec<Histogram> = Vec::new();
    for obs in observations {
        if !is_cpu_cluster_channel(&obs.channel) {
            continue;
        }
        let buckets = parse_buckets(&obs.states)?;
        let repeat = histograms
            .iter()
            .filter(|h| h.key.0 == obs.group && h.key.1 == obs.channel)
            .count();
        histograms.push(Histogram {
            key: (obs.group, obs.channel, repeat),
            buckets,
        });
    }
    (!histograms.is_empty()).then_some(histograms)
}

/// Mean CPU power between two samples `elapsed_ns` apart.
///
/// `None` when the samples do not hold the same channels and buckets, a count
/// went backwards, or no cluster ticked at all. The last one is a histogram
/// that is not being filled: the CPU reading it is awake.
fn mean_watts(from: &[Histogram], to: &[Histogram], elapsed_ns: u64) -> Option<f64> {
    if elapsed_ns == 0 || from.len() != to.len() {
        return None;
    }
    let full_ticks = elapsed_ns as f64 / 1e9 * TICKS_PER_SECOND;
    let mut watts = 0.0;
    let mut any_ticks = false;
    for current in to {
        let previous = from.iter().find(|h| h.key == current.key)?;
        if previous.buckets.len() != current.buckets.len() {
            return None;
        }
        let mut ticks = 0.0;
        let mut weighted = 0.0;
        for ((_, before), (midpoint, after)) in previous.buckets.iter().zip(&current.buckets) {
            let count = i128::from(*after) - i128::from(*before);
            if count < 0 {
                return None;
            }
            ticks += count as f64;
            weighted += count as f64 * midpoint;
        }
        any_ticks |= ticks > 0.0;
        // More ticks than the window holds means the cluster was powered
        // throughout, so the mean is over the ticks themselves.
        watts += weighted / ticks.max(full_ticks);
    }
    any_ticks.then_some(watts)
}

/// Turns raw histogram samples into CPU watts over the time between them.
#[derive(Debug, Default)]
pub struct PmpTracker {
    baseline: Option<(u64, Vec<Histogram>)>,
    watts: Option<f64>,
    /// Every channel seen so far. A chip's clusters do not change, so a
    /// sample that lacks one of these is incomplete however many samples in
    /// a row lack it. Kept across [`PmpTracker::reset`].
    known: Vec<ChannelKey>,
}

impl PmpTracker {
    /// Feed one raw sample taken at `observed_at_ns`.
    ///
    /// A sample closer than [`MIN_WINDOW_NS`] to the previous one keeps that
    /// baseline and the reading. One that cannot be read, or that lacks a
    /// cluster seen before, drops both.
    pub fn observe_sample(
        &mut self,
        observed_at_ns: u64,
        observations: impl IntoIterator<Item = HistogramObservation>,
    ) {
        let Some(current) = parse_sample(observations).filter(|sample| self.is_complete(sample))
        else {
            self.reset();
            return;
        };
        for histogram in &current {
            if !self.known.contains(&histogram.key) {
                self.known.push(histogram.key.clone());
            }
        }
        if let Some((baseline_ns, baseline)) = &self.baseline {
            let elapsed_ns = observed_at_ns.saturating_sub(*baseline_ns);
            if elapsed_ns < MIN_WINDOW_NS {
                return;
            }
            self.watts = mean_watts(baseline, &current, elapsed_ns);
        }
        self.baseline = Some((observed_at_ns, current));
    }

    /// CPU power over the latest window, in watts.
    pub fn watts(&self) -> Option<f64> {
        self.watts
    }

    /// Forget the baseline and the reading, so that a later start does not
    /// average over the time in between.
    pub fn reset(&mut self) {
        self.baseline = None;
        self.watts = None;
    }

    /// Whether `sample` has every channel seen so far.
    fn is_complete(&self, sample: &[Histogram]) -> bool {
        self.known
            .iter()
            .all(|key| sample.iter().any(|histogram| histogram.key == *key))
    }
}

/// Where a CPU power reading came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuPowerSource {
    /// The `Energy Model` counters.
    EnergyModel,
    /// The PMP energy histograms.
    PmpHistogram,
}

/// Pick the CPU rail's reading: the `Energy Model` counters while they are
/// publishing, then the PMP histogram, otherwise nothing.
pub fn select_cpu_power(
    energy_model: Option<f64>,
    pmp_histogram: Option<f64>,
) -> Option<(f64, CpuPowerSource)> {
    energy_model
        .map(|watts| (watts, CpuPowerSource::EnergyModel))
        .or_else(|| pmp_histogram.map(|watts| (watts, CpuPowerSource::PmpHistogram)))
}

#[cfg(test)]
#[path = "pmp/tests.rs"]
mod tests;
