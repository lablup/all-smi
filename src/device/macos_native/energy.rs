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

//! Energy Model channel classification and per-channel power
//!
//! The pure half of the IOReport power readings: which `Energy Model` channels
//! feed each rail, and how a channel's cumulative counter and its publication
//! timestamps become watts. Nothing here calls IOReport, so the behavior is
//! tested from recorded inventories and timestamps. The hardware measurements
//! behind these rules are in the `ioreport` module docs.
//!
//! ## Multi-die packages
//!
//! The one multi-die inventory recorded so far is an Apple M1 Ultra
//! (Mac13,2, macOS 27.0, `tests/fixtures/ioreport/m1_ultra_energy_model.tsv`).
//! Of its 321 channels, only CPU channels carry the `DIE_<n>_` prefix (34:
//! clusters, per-core channels, `_CPM`, and one `DIE_<n>_CPU Energy` per
//! die). Every other block names its die with a suffix: `ANE0_0` and
//! `ANE0_1`, `DRAM0_0` and `DRAM0_1`, and the same for `ISP`, `AVE`, `MSR`,
//! `DCS`, and `AMCC`. The GPU has a single `GPU0_0` (and `GPU SRAM0_0`) next
//! to `GPU Energy`. No package `CPU Energy`, `ANE`, or `DRAM` sits beside the
//! per-die channels, so summing `DIE_<n>_CPU Energy` and the `<block><n>_<m>`
//! channels counts each die exactly once, which the rules below already do.
//!
//! `DIE_<n>_` handling for GPU, ANE, and DRAM therefore stays as it is: no
//! recorded chip has such a channel, so none classifies. A chip that adds one
//! has to be recorded first, because only its inventory can show whether a
//! package channel sits next to it, and a per-die sum must never be added to
//! a package total.
//!
//! [`sum_rails`] enforces that on every rail where the matching rules could
//! meet both: only the least specific family present in a sample feeds the
//! rail. A sample with the package `CPU Energy` takes the CPU rail from it
//! alone and ignores `DIE_<n>_CPU Energy`. Without `GPU Energy`, the GPU
//! falls back to the `GPU<n>` channels, which on an M5 Max match
//! `GPU Energy`, and to `GPU<n>_<m>` only when the sample has no `GPU<n>`.
//! ANE and DRAM take bare `ANE` / `DRAM` when present, otherwise `ANE<n>` /
//! `DRAM<n>`, and `ANE<n>_<m>` / `DRAM<n>_<m>` only when neither is there. No
//! recorded chip exercises the guard. Besides `GPU Energy`, each recorded
//! inventory has one family per rail (the M5 Max `CPU Energy`, `GPU0`,
//! `ANE0`, and `DRAM0`; the M1 Ultra `DIE_<n>_CPU Energy`, `GPU0_0`,
//! `ANE0_<m>`, and `DRAM0_<m>`), so both read as before. It is for the
//! multi-die chips nobody has recorded yet, such as the M2 Ultra and M3
//! Ultra.
//!
//! [`EnergyTracker`] keys channels by name. The M1 Ultra lists 130 `DTL`
//! names (`ECPUDTL*`, `PCPUDTL*`, `PCPU1DTL*`) twice each, with no prefix to
//! tell the two apart. None of them classifies, which is what keeps the key
//! unambiguous.
//!
//! ## Counters nobody is publishing (issue #549)
//!
//! The mJ channels advance only while a privileged client is asking the PMGR
//! driver for them (see the `ioreport` module docs). Without one the counter
//! keeps its last nonzero value and its last timestamp, so the rail has no
//! reading: [`EnergyReadings`] carries `None` for it, never 0 W. A channel
//! counts as publishing only while its latest span is both short and recent.
//! The hardware keeps accumulating while nothing is published, so the first
//! publication after a gap carries the whole gap: on an M1 Ultra one landed
//! with 891922 mJ over about 64 s after a 60 s freeze. That is an average
//! over the gap, not a current reading, so it only restarts the baseline and
//! the next publication closes the first usable span. A CPU rail that is
//! stamped but does not move has no reading either
//! ([`EnergyTracker::readings`]).
//!
//! `GPU Energy` is exempt. The AGX driver stamps it itself, whether or not
//! anyone privileged is listening, so a rail that has it always reads: 0 W
//! means an idle GPU, except before its first span closes and once it has not
//! been stamped for 10 s, which read 0 W as well.

use std::collections::HashMap;

/// Shortest publication span turned into a reading, in nanoseconds.
///
/// A publication is sometimes followed a few ms later by a small second one:
/// 9 to 26 ms after the batch on an M5 Max, 12 to 29 ms after the mJ channels
/// on an M1 Ultra, whose `GPU Energy` also moved its stamp 6 to 12 ms with no
/// energy when a sample landed before its next publication. Dividing that
/// tail by its own span would report a spike (or, for the empty one, 0 W), so
/// a span this short leaves the baseline in place and the tail's energy and
/// time fold into the next span. Real spans are far longer: ~2.1 s for the
/// batched mJ channels on an M5 Max and 0.42 to 1.69 s on an M1 Ultra (two
/// publications per ~2.1 s), 110 to 246 ms for `GPU Energy` on an M1 Ultra,
/// and one poll interval for channels stamped at sample time.
const MIN_PUBLICATION_SPAN_NS: u64 = 50_000_000;

/// How long a channel may go without publishing before its held reading is
/// dropped, in nanoseconds. Keeps a stalled provider from showing as live.
///
/// A span longer than this is not a current reading either, unless the caller
/// polls so rarely that the span is mostly the poll interval (see
/// [`current_span_limit`]).
pub(super) const STALE_PUBLICATION_NS: u64 = 10_000_000_000;

/// Age of the last publication from which a rail is called quiet, in
/// nanoseconds. More than twice the longest normal span (2.23 s), and half of
/// [`STALE_PUBLICATION_NS`], so a replacement source started when a rail goes
/// quiet has a window of its own by the time the held reading expires. That
/// holds for polls up to 5 s apart; a slower poll can find the reading expired
/// at once, and then reports one tick without a reading.
const QUIET_PUBLICATION_NS: u64 = 5_000_000_000;

/// Longest publication span that still describes the present, for a channel
/// last observed `poll_gap_ns` ago.
///
/// Normally [`STALE_PUBLICATION_NS`]. Publications between two polls are not
/// seen one by one, so at `--interval 60` a healthy counter closes spans of
/// about 60 s; those are the poll window's average, as residency is, and must
/// not be mistaken for a counter that stopped.
fn current_span_limit(poll_gap_ns: u64) -> u64 {
    STALE_PUBLICATION_NS.max(poll_gap_ns.saturating_add(QUIET_PUBLICATION_NS))
}

/// How far ahead of the observation time a driver timestamp may sit and still
/// be trusted, in nanoseconds.
///
/// A stamp on the observation clock is never later than the observation: the
/// driver writes the element before `IOReportCreateSamples` returns, and
/// `observed_at_ns` is read after it returns. A stamp further ahead than this
/// comes from another clock (for example a driver on `mach_continuous_time`
/// after a system sleep) or is not a timestamp at all (the element layout
/// changed), and honoring it would let a stalled channel hold its reading
/// forever, since the staleness check below can never see it fall behind. 1 s
/// of slack is deliberate headroom, not a measured bound.
const MAX_TIMESTAMP_LEAD_NS: u64 = 1_000_000_000;

/// The power rail an `Energy Model` channel is summed into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnergyRail {
    /// `CPU Energy`, or `DIE_<n>_CPU Energy` on multi-die packages (one per
    /// die on an M1 Ultra, which has no package `CPU Energy`). A sample with
    /// both counts only the package channel.
    Cpu,
    /// `GPU Energy`.
    Gpu,
    /// `GPU<n>` or `GPU<n>_<m>`, counted only when a sample has no
    /// `GPU Energy` channel, and `GPU<n>_<m>` only when it has no `GPU<n>`
    /// either. On an M5 Max `GPU0` matches `GPU Energy`. On an M1 Ultra
    /// `GPU0_0` read 0.963 and 0.938 of it over ~29 s windows with the GPU
    /// drawing 38 to 81 mW: `GPU SRAM0_0`, which no rule sums, accounts for
    /// 3.3 and 2.9 points of that gap and window-edge noise at that power for
    /// the rest, so a chip that fell back to `GPU<n>_<m>` would read about
    /// 3 % low.
    GpuFallback,
    /// `ANE`, `ANE<n>`, or `ANE<n>_<m>` (`ANE0_0` and `ANE0_1`, one per die,
    /// on an M1 Ultra). A sample with more than one of these shapes counts
    /// only the least specific one present.
    Ane,
    /// `DRAM`, `DRAM<n>`, or `DRAM<n>_<m>` (`DRAM0_0` and `DRAM0_1` on an M1
    /// Ultra), with the same precedence as [`EnergyRail::Ane`].
    Dram,
}

/// Classify an `Energy Model` channel by its exact name.
///
/// This is the single list of energy channels all-smi reads, so anything that
/// needs the set (the IOReport subscription filter, for one) should ask here
/// rather than keep its own names. Every other channel in the group returns
/// `None` and is never summed: on an M5 Max that is 359 of 364 channels
/// (clusters, per-core channels, `_SRAM`, and 300 `DTL` telemetry channels
/// under the `CPU Energy` roll-up), and on an M1 Ultra 313 of 321 (the same
/// families per die, `GPU SRAM0_0`, and the `apciec<n> Energy` and
/// `PCIe Port <n> Energy` channels, whose ` Energy` suffix matches no rule).
pub(crate) fn classify_energy_channel(name: &str) -> Option<EnergyRail> {
    if name == "GPU Energy" {
        Some(EnergyRail::Gpu)
    } else if name.ends_with("CPU Energy") {
        Some(EnergyRail::Cpu)
    } else if name != "GPU" && is_top_level_name(name, "GPU") {
        Some(EnergyRail::GpuFallback)
    } else if is_top_level_name(name, "ANE") {
        Some(EnergyRail::Ane)
    } else if is_top_level_name(name, "DRAM") {
        Some(EnergyRail::Dram)
    } else {
        None
    }
}

/// A non-empty run of ASCII digits.
fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// `prefix`, `prefix<n>`, or `prefix<n>_<m>`: a block's own channel, as
/// opposed to a sub-channel such as `ANE0_SRAM`.
fn is_top_level_name(name: &str, prefix: &str) -> bool {
    let Some(rest) = name.strip_prefix(prefix) else {
        return false;
    };
    if rest.is_empty() {
        return true;
    }
    match rest.split_once('_') {
        Some((unit, instance)) => is_digits(unit) && is_digits(instance),
        None => is_digits(rest),
    }
}

/// Joules per counter unit for an IOReport energy unit label.
///
/// Unrecognized labels are read as nanojoules, the finest unit the group uses.
pub(super) fn joules_per_count(unit: &str) -> f64 {
    match unit {
        "mJ" => 1e-3,
        "uJ" => 1e-6,
        "nJ" => 1e-9,
        _ => 1e-9,
    }
}

/// Power per rail, in watts. `None` means the rail has no reading: its
/// channels are missing, not publishing, or have not closed a span yet.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct EnergyReadings {
    pub cpu: Option<f64>,
    pub gpu: Option<f64>,
    pub ane: Option<f64>,
    pub dram: Option<f64>,
}

impl EnergyReadings {
    /// SoC package power, from [`package_power`]. DRAM sits outside the
    /// package.
    #[cfg(test)]
    pub fn package(&self) -> Option<f64> {
        package_power(self.cpu, self.gpu, self.ane)
    }
}

/// SoC package power: CPU + GPU + ANE.
///
/// `None` unless both the CPU and the GPU are known, because a total without
/// one of them would pass for a much smaller total. A missing ANE reading
/// leaves the total at CPU + GPU: the ANE is idle most of the time, and its
/// counter stops together with the CPU one on every chip measured so far, so
/// requiring it would discard the totals the PMP histogram makes possible.
pub fn package_power(cpu: Option<f64>, gpu: Option<f64>, ane: Option<f64>) -> Option<f64> {
    Some(cpu? + gpu? + ane.unwrap_or(0.0))
}

/// The package CPU roll-up. A sample that has it takes the CPU rail from it
/// alone.
const PACKAGE_CPU_ENERGY: &str = "CPU Energy";

/// Watts of one rail's channels, kept apart by how specific their names are,
/// so that only the least specific family present in a sample feeds the
/// rail. Index 0 is the package name (`CPU Energy`, `ANE`, `DRAM`), 1 the
/// numbered block (`GPU<n>`, `ANE<n>`, `DRAM<n>`; `DIE_<n>_CPU Energy` for
/// the CPU), and 2 the per-die suffix (`GPU<n>_<m>`, `ANE<n>_<m>`,
/// `DRAM<n>_<m>`).
///
/// The outer `Option` is whether the family is present, the inner one whether
/// all of its channels have a reading: a sum missing one die would understate
/// the rail, so one unread channel leaves the family without a reading.
#[derive(Default)]
struct Families([Option<Option<f64>>; 3]);

impl Families {
    fn add(&mut self, family: usize, watts: Option<f64>) {
        let sum = self.0[family].get_or_insert(Some(0.0));
        *sum = sum.zip(watts).map(|(sum, watts)| sum + watts);
    }

    /// The least specific family present; `None` when there is none or it
    /// has no reading.
    fn total(&self) -> Option<f64> {
        self.0.iter().flatten().next().copied().flatten()
    }
}

/// Which family a name that already matched `prefix`, `prefix<n>`, or
/// `prefix<n>_<m>` belongs to (see [`Families`]).
fn family(name: &str, prefix: &str) -> usize {
    match name.strip_prefix(prefix) {
        Some("") => 0,
        Some(rest) if rest.contains('_') => 2,
        _ => 1,
    }
}

/// Sum per-channel watts into rails.
///
/// A channel's watts may be `None` for "no reading". Channels that do not
/// classify are ignored. Where a package channel and
/// per-die ones could both match, only one of them feeds the rail, so a
/// per-die sum is never added to a package total. Which one depends on the
/// whole set, so every rail is resolved after every channel has been seen:
/// - CPU: the package `CPU Energy` when the set has it, and the
///   `DIE_<n>_CPU Energy` channels summed otherwise.
/// - GPU: `GPU Energy` when the set has it, 0 W included; otherwise the
///   `GPU<n>` channels, and the `GPU<n>_<m>` channels only when there is no
///   `GPU<n>` either.
/// - ANE and DRAM: bare `ANE` / `DRAM` when the set has it; otherwise the
///   `ANE<n>` / `DRAM<n>` channels, and the `ANE<n>_<m>` / `DRAM<n>_<m>`
///   channels only when there is neither.
pub fn sum_rails<'a, W: Into<Option<f64>>>(
    channels: impl IntoIterator<Item = (&'a str, W)>,
) -> EnergyReadings {
    let mut cpu = Families::default();
    let mut gpu_energy: Option<f64> = None;
    let mut gpu_fallback = Families::default();
    let mut ane = Families::default();
    let mut dram = Families::default();

    for (name, watts) in channels {
        let watts = watts.into();
        match classify_energy_channel(name) {
            Some(EnergyRail::Cpu) => cpu.add(usize::from(name != PACKAGE_CPU_ENERGY), watts),
            Some(EnergyRail::Gpu) => {
                *gpu_energy.get_or_insert(0.0) += watts.unwrap_or(0.0);
            }
            Some(EnergyRail::GpuFallback) => gpu_fallback.add(family(name, "GPU"), watts),
            Some(EnergyRail::Ane) => ane.add(family(name, "ANE"), watts),
            Some(EnergyRail::Dram) => dram.add(family(name, "DRAM"), watts),
            None => {}
        }
    }

    EnergyReadings {
        cpu: cpu.total(),
        gpu: gpu_energy.or_else(|| gpu_fallback.total()),
        ane: ane.total(),
        dram: dram.total(),
    }
}

/// One energy channel as read from a raw (non-delta) IOReport sample.
#[derive(Debug, Clone, PartialEq)]
pub struct EnergyObservation {
    pub channel: String,
    pub unit: String,
    /// Cumulative counter value, in `unit`.
    pub value: i64,
    /// When the driver last published `value`, in nanoseconds on the
    /// `mach_absolute_time` clock. `None` when the channel carries no usable
    /// timestamp.
    pub timestamp_ns: Option<u64>,
}

/// Baseline and latest reading for one tracked channel.
#[derive(Debug, Clone)]
struct ChannelState {
    /// Counter value the next span is measured from.
    baseline_value: i64,
    /// Publication time the next span is measured from, in nanoseconds.
    baseline_ns: u64,
    /// The previous observation's value and time, to catch a counter that
    /// moves while its timestamp stands still.
    last_value: i64,
    last_ns: u64,
    /// When the previous observation of this channel was taken, in
    /// nanoseconds on the observation clock. Used to rebase the baseline
    /// when the channel switches from driver timestamps to the observation
    /// clock, so the switch does not mix a driver timestamp with an
    /// observation time.
    last_observed_ns: u64,
    /// Watts over the most recent span. `None` until the first span closes,
    /// after a counter reset, once the channel goes stale, and after a span
    /// too long to describe the present (see [`current_span_limit`]).
    watts: Option<f64>,
    /// The channel has stopped publishing: its last publication was already
    /// stale when first seen, went stale since, or was an isolated one after
    /// a gap. Cleared when a current span closes.
    stopped: bool,
    /// A counter that stands still is an idle block, not a silent driver
    /// (`GPU Energy`). Matters only on the observation clock, where there is
    /// no publication stamp to tell the two apart.
    still_means_idle: bool,
    /// Timed by when samples were taken instead of by the driver's
    /// timestamps. Set once those timestamps prove unusable (missing, frozen
    /// while the value moves, or later than the observation), never cleared.
    /// The switch restarts the span from the previous observation, so the
    /// first reading on the observation clock is the poll window, not a
    /// span that mixes a driver timestamp with an observation time.
    observation_clock: bool,
    /// Sequence number of the last sample this channel appeared in.
    last_seen: u64,
}

/// Whether `ts` could plausibly be a publication timestamp on the observation
/// clock, given that the observation happened at `observed_at_ns`. See
/// [`MAX_TIMESTAMP_LEAD_NS`] for why a stamp further ahead cannot be one.
fn plausible_timestamp(ts: u64, observed_at_ns: u64) -> bool {
    ts <= observed_at_ns.saturating_add(MAX_TIMESTAMP_LEAD_NS)
}

impl ChannelState {
    fn first_sighting(obs: &EnergyObservation, observed_at_ns: u64, sample: u64) -> Self {
        let usable_ts = obs
            .timestamp_ns
            .filter(|ts| plausible_timestamp(*ts, observed_at_ns));
        let published_ns = usable_ts.unwrap_or(observed_at_ns);
        Self {
            baseline_value: obs.value,
            baseline_ns: published_ns,
            last_value: obs.value,
            last_ns: published_ns,
            last_observed_ns: observed_at_ns,
            watts: None,
            stopped: observed_at_ns.saturating_sub(published_ns) > STALE_PUBLICATION_NS,
            still_means_idle: classify_energy_channel(&obs.channel) == Some(EnergyRail::Gpu),
            observation_clock: usable_ts.is_none(),
            last_seen: sample,
        }
    }

    fn observe(&mut self, obs: &EnergyObservation, observed_at_ns: u64) {
        let stamped = match obs.timestamp_ns {
            // A counter that moved while its timestamp did not is not being
            // stamped at publication, so its timestamps cannot time a span.
            // A timestamp further ahead of the observation than plausible is
            // not on our clock at all, so it cannot time a span either.
            Some(ts) if !self.observation_clock && plausible_timestamp(ts, observed_at_ns) => {
                (ts != self.last_ns || obs.value == self.last_value).then_some(ts)
            }
            _ => None,
        };
        let poll_gap_ns = observed_at_ns.saturating_sub(self.last_observed_ns);
        let published_ns = match stamped {
            Some(ts) => ts,
            None => {
                // First fallback for this channel: the driver's timestamps
                // are unusable. Rebase the baseline onto the observation
                // clock at the previous observation instead of leaving it on
                // a driver timestamp, so this span is the poll window
                // between the previous and current observation rather than
                // a span mixing the two clocks.
                if !self.observation_clock {
                    self.baseline_value = self.last_value;
                    self.baseline_ns = self.last_observed_ns;
                    self.last_ns = self.last_observed_ns;
                    self.observation_clock = true;
                }
                // Without a stamp, the value moving is the only sign of a
                // publication. A counter standing still has published
                // nothing, so its reading is held and then expires.
                if obs.value == self.last_value && !self.still_means_idle {
                    self.last_ns
                } else {
                    observed_at_ns
                }
            }
        };
        self.last_value = obs.value;
        self.last_ns = published_ns;
        self.last_observed_ns = observed_at_ns;

        if obs.value < self.baseline_value || published_ns < self.baseline_ns {
            // Counter reset. There is no valid span to report until the next
            // publication closes one from here.
            self.baseline_value = obs.value;
            self.baseline_ns = published_ns;
            self.watts = None;
            return;
        }

        let span_ns = published_ns - self.baseline_ns;
        if span_ns >= MIN_PUBLICATION_SPAN_NS {
            let counts = i128::from(obs.value) - i128::from(self.baseline_value);
            let joules = counts as f64 * joules_per_count(&obs.unit);
            self.stopped = span_ns > current_span_limit(poll_gap_ns);
            self.watts = (!self.stopped).then_some(joules / (span_ns as f64 / 1e9));
            self.baseline_value = obs.value;
            self.baseline_ns = published_ns;
        } else {
            // Nothing published since the baseline, or only a split
            // publication's tail. Hold the previous reading.
            tracing::trace!(
                channel = obs.channel.as_str(),
                "no new energy publication span; holding the previous reading"
            );
        }

        if observed_at_ns.saturating_sub(published_ns) > STALE_PUBLICATION_NS {
            self.watts = None;
            self.stopped = true;
        }
    }

    /// Whether the channel has stopped publishing or is about to be called
    /// stopped. False while a channel only waits for its first span.
    fn is_quiet(&self) -> bool {
        self.stopped || self.last_observed_ns.saturating_sub(self.last_ns) > QUIET_PUBLICATION_NS
    }
}

/// Turns raw energy counters into watts, timing each channel by its own
/// publication timestamps.
///
/// Power for a channel is `(value - baseline value) / (timestamp - baseline
/// timestamp)`, evaluated when the channel publishes. Between publications the
/// previous reading is held rather than replaced by 0 W, and the poll interval
/// never enters the calculation. Feed it every raw sample, in order.
#[derive(Debug, Default)]
pub struct EnergyTracker {
    channels: HashMap<String, ChannelState>,
    /// Number of samples observed so far.
    samples: u64,
}

impl EnergyTracker {
    /// Feed one raw sample.
    ///
    /// `observed_at_ns` is when the sample was taken, on the same clock as the
    /// timestamps. Channels that do not classify into a rail are ignored.
    pub fn observe_sample(
        &mut self,
        observed_at_ns: u64,
        observations: impl IntoIterator<Item = EnergyObservation>,
    ) {
        self.samples += 1;
        for obs in observations {
            if classify_energy_channel(&obs.channel).is_none() {
                continue;
            }
            if let Some(state) = self.channels.get_mut(&obs.channel) {
                state.observe(&obs, observed_at_ns);
                state.last_seen = self.samples;
            } else {
                let state = ChannelState::first_sighting(&obs, observed_at_ns, self.samples);
                self.channels.insert(obs.channel, state);
            }
        }
    }

    /// Power per rail as of the most recent sample. A rail without a current
    /// reading is `None` (see [`EnergyReadings`]).
    ///
    /// A CPU rail of exactly 0 W is no reading either. The CPU taking the
    /// sample draws power, so a counter that is stamped again without having
    /// moved is not being filled.
    pub fn readings(&self) -> EnergyReadings {
        let rails = self.rails();
        EnergyReadings {
            cpu: rails.cpu.filter(|watts| *watts > 0.0),
            ..rails
        }
    }

    /// The latest sample's channels summed into rails, as they are.
    fn rails(&self) -> EnergyReadings {
        sum_rails(self.latest().map(|(name, state)| (name, state.watts)))
    }

    /// Whether the CPU rail needs another source: the latest sample has no
    /// CPU channel, one feeding the rail is not publishing, or the rail does
    /// not move although it is stamped (see [`EnergyTracker::readings`]).
    ///
    /// Stays false at startup while a fresh counter waits for its first span,
    /// and turns true a few seconds before a held reading expires.
    pub fn cpu_rail_is_quiet(&self) -> bool {
        let has_package = self.latest().any(|(name, _)| name == PACKAGE_CPU_ENERGY);
        let mut feeding = self
            .latest()
            .filter(|(name, _)| classify_energy_channel(name) == Some(EnergyRail::Cpu))
            .filter(|(name, _)| !has_package || *name == PACKAGE_CPU_ENERGY)
            .peekable();
        feeding.peek().is_none()
            || feeding.any(|(_, state)| state.is_quiet())
            || self.rails().cpu == Some(0.0)
    }

    /// The channels of the most recent sample.
    fn latest(&self) -> impl Iterator<Item = (&str, &ChannelState)> {
        self.channels
            .iter()
            .filter(|(_, state)| state.last_seen == self.samples)
            .map(|(name, state)| (name.as_str(), state))
    }
}

#[cfg(test)]
#[path = "energy/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "energy/m1_ultra_tests.rs"]
mod m1_ultra_tests;

#[cfg(test)]
#[path = "energy/guard_tests.rs"]
mod guard_tests;

#[cfg(test)]
#[path = "energy/unpublished_tests.rs"]
mod unpublished_tests;
