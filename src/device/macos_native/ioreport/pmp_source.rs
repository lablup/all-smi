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

//! The IOReport side of the PMP energy histograms: opening the subscription
//! and reading samples into [`PmpTracker`]. What the numbers mean is in the
//! `pmp` module docs.
//!
//! The source is separate from the main subscription and opened only once the
//! `Energy Model` CPU rail is found quiet, because it is not free: on the
//! chips measured, enumerating one group takes 30 to 75 ms, whether or not
//! the group exists, and each sample adds 10 to 18 ms of mostly waiting. A
//! host whose counters are being published never pays either, and a host
//! without the groups pays the enumeration once per process.

use super::{
    ChannelGroupQuery, IOReportCreateSamples, IOReportCreateSubscription, IOReportIterator,
    IOReportMergeChannels, IOReportSubscriptionRef, MergedChannels, get_cfstring_refs, mach_now_ns,
    spawn_channel_query,
};
use crate::device::macos_native::pmp::{HistogramObservation, PmpTracker, is_cpu_cluster_channel};
use core_foundation::base::CFRelease;
use core_foundation::dictionary::{
    CFDictionaryCreateMutableCopy, CFDictionaryRef, CFMutableDictionaryRef,
};
use std::ffi::c_void;
use std::ptr;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// The CPU cluster channels of every PMP group on this host, or `None` when
/// it has none. Fixed by the hardware, so enumerated once per process.
static PMP_CHANNELS: OnceLock<Option<MergedChannels>> = OnceLock::new();

/// Enumerate the PMP groups, all at once, and merge what they hold.
///
/// `None` when no group has a CPU cluster channel, and also when one of the
/// queries failed: its clusters would be missing from every later sum.
fn enumerate_channels() -> Option<MergedChannels> {
    let refs = get_cfstring_refs();
    let queries = refs.pmp_groups.map(|group| {
        spawn_channel_query(ChannelGroupQuery {
            group,
            subgroup: refs.pmp_energy,
            keep: is_cpu_cluster_channel,
            whole_group_if_unmatched: false,
        })
    });
    let mut complete = true;
    let mut merged: CFDictionaryRef = ptr::null();
    for query in queries {
        let Ok(channels) = query.join() else {
            complete = false;
            continue;
        };
        if channels.is_null() {
            continue;
        }
        if merged.is_null() {
            merged = channels;
            continue;
        }
        // SAFETY: both are live, owned (+1) dictionaries with a mutable
        // channel array (see `retain_channels`). `channels` is released once
        // its contents have been merged and is not used afterwards.
        unsafe {
            IOReportMergeChannels(merged, channels, ptr::null());
            CFRelease(channels as *const c_void);
        }
    }
    if merged.is_null() {
        return None;
    }
    if !complete {
        // SAFETY: `merged` is the one owned (+1) dictionary left, and it is
        // not returned.
        unsafe { CFRelease(merged as *const c_void) };
        return None;
    }
    Some(MergedChannels(merged))
}

/// An open subscription to the CPU cluster histograms.
pub(super) struct OpenPmp {
    subscription: IOReportSubscriptionRef,
    channels: CFMutableDictionaryRef,
    tracker: PmpTracker,
}

impl OpenPmp {
    fn open() -> Option<Self> {
        let MergedChannels(merged) = PMP_CHANNELS.get_or_init(enumerate_channels).as_ref()?;
        // SAFETY: `merged` is owned by the process-wide cache and never
        // released or mutated; the subscription gets its own mutable copy,
        // owned by the returned value and released in `Drop`, or here when
        // the subscription fails.
        unsafe {
            let channels = CFDictionaryCreateMutableCopy(
                core_foundation::base::kCFAllocatorDefault,
                0,
                *merged,
            );
            if channels.is_null() {
                return None;
            }
            let mut subscribed: CFMutableDictionaryRef = ptr::null_mut();
            let subscription =
                IOReportCreateSubscription(ptr::null(), channels, &mut subscribed, 0, ptr::null());
            if subscription.is_null() {
                CFRelease(channels as *const c_void);
                return None;
            }
            Some(Self {
                subscription,
                channels,
                tracker: PmpTracker::default(),
            })
        }
    }

    /// Take one raw sample and track it. Returns how long the call took.
    fn sample(&mut self) -> Duration {
        let (took, observed_at_ns, histograms) = self.read();
        self.tracker.observe_sample(observed_at_ns, histograms);
        took
    }

    /// Read every histogram once: how long the sample call took, when it
    /// returned, and the cumulative counts. A failed sample has no channels,
    /// which clears the tracker's reading.
    pub(super) fn read(&self) -> (Duration, u64, Vec<HistogramObservation>) {
        let started = Instant::now();
        // SAFETY: both pointers are owned by `self` and valid until `Drop`.
        // The result is a +1 dictionary whose ownership moves into the
        // iterator below, which releases it; null is handled there too.
        let sample =
            unsafe { IOReportCreateSamples(self.subscription, self.channels, ptr::null()) };
        let took = started.elapsed();
        let observed_at_ns = mach_now_ns();
        let histograms = IOReportIterator::new(sample)
            .map(|item| HistogramObservation {
                states: item.get_residencies(),
                group: item.group,
                channel: item.channel,
            })
            .collect();
        (took, observed_at_ns, histograms)
    }
}

impl Drop for OpenPmp {
    fn drop(&mut self) {
        // SAFETY: `channels` is the +1 copy made in `open`, released once.
        // The subscription is left to the system, as `IOReport`'s is.
        unsafe { CFRelease(self.channels as *const c_void) };
    }
}

/// The CPU histograms, opened on first use.
#[derive(Default)]
pub(super) enum PmpSource {
    #[default]
    Unopened,
    /// This host has no PMP energy channels, or they could not be subscribed
    /// to. Not retried.
    Absent,
    Open(Box<OpenPmp>),
}

impl PmpSource {
    /// Take a sample, opening the source first if it never was. Returns how
    /// long the sample call took, zero when there is no source.
    pub(super) fn sample(&mut self) -> Duration {
        if matches!(self, Self::Unopened) {
            *self = match OpenPmp::open() {
                Some(open) => Self::Open(Box::new(open)),
                None => Self::Absent,
            };
        }
        match self {
            Self::Open(open) => open.sample(),
            Self::Unopened | Self::Absent => Duration::ZERO,
        }
    }

    /// Stop using the source for now. The subscription stays open but is not
    /// sampled, and the next use starts a new window.
    pub(super) fn pause(&mut self) {
        if let Self::Open(open) = self {
            open.tracker.reset();
        }
    }

    /// CPU power over the latest window, in watts.
    pub(super) fn watts(&self) -> Option<f64> {
        match self {
            Self::Open(open) => open.tracker.watts(),
            Self::Unopened | Self::Absent => None,
        }
    }
}
