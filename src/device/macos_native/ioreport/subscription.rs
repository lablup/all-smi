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

//! An IOReport subscription and everything it owns, released on drop.
//!
//! `IOReportSubscriptionRef` is a Core Foundation object holding a connection
//! to the kernel, and the caller owns it. Leaving it unreleased costs a mach
//! port and about 16 KB per subscription (measured on an M1 Ultra, macOS
//! 27.3: 100 subscriptions left 100 ports, none once each was released), which
//! adds up in a library consumer that opens and drops clients. Samples and
//! deltas are independent objects and outlive the subscription they came from.

use super::{IOReportCreateSamples, IOReportCreateSubscription, IOReportSubscriptionRef};
use core_foundation::base::{CFRelease, CFTypeRef, kCFAllocatorDefault};
use core_foundation::dictionary::{
    CFDictionaryCreateMutableCopy, CFDictionaryRef, CFMutableDictionaryRef,
};
use std::ptr;

/// An open subscription and the channel description it samples.
pub(super) struct Subscription {
    handle: IOReportSubscriptionRef,
    channels: CFMutableDictionaryRef,
}

impl Subscription {
    /// Subscribe to every channel `description` lists.
    ///
    /// Borrows `description`, which the caller keeps alive for this call and
    /// still owns afterwards; the subscription works on its own copy.
    pub(super) fn open(description: CFDictionaryRef) -> Result<Self, &'static str> {
        if description.is_null() {
            return Err("No IOReport channels to subscribe to");
        }
        // SAFETY: `description` is a live dictionary, null-checked above. The
        // mutable copy is owned (+1) by the returned value and released in
        // `Drop`, or here when the subscription fails. `subscribed` is an out
        // parameter that comes back as a separate owned (+1) dictionary, which
        // nothing here reads and the subscription does not depend on, so it is
        // released at once.
        unsafe {
            let channels = CFDictionaryCreateMutableCopy(kCFAllocatorDefault, 0, description);
            if channels.is_null() {
                return Err("Failed to create mutable channel dictionary");
            }
            let mut subscribed: CFMutableDictionaryRef = ptr::null_mut();
            let handle =
                IOReportCreateSubscription(ptr::null(), channels, &mut subscribed, 0, ptr::null());
            if handle.is_null() {
                CFRelease(channels as CFTypeRef);
                return Err("Failed to create IOReport subscription");
            }
            if !subscribed.is_null() {
                CFRelease(subscribed as CFTypeRef);
            }
            Ok(Self { handle, channels })
        }
    }

    /// Take one raw sample: an owned (+1) dictionary the caller releases, or
    /// null when the call failed.
    pub(super) fn sample(&self) -> CFDictionaryRef {
        // SAFETY: both pointers are owned by `self` and valid until `Drop`.
        unsafe { IOReportCreateSamples(self.handle, self.channels, ptr::null()) }
    }

    /// The description this subscription samples, for the tests that check it
    /// is not shared.
    #[cfg(test)]
    pub(super) fn channels(&self) -> CFDictionaryRef {
        self.channels as CFDictionaryRef
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        // SAFETY: both are the owned (+1) objects made in `open`, non-null
        // there and released only here.
        unsafe {
            CFRelease(self.handle as CFTypeRef);
            CFRelease(self.channels as CFTypeRef);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{get_io_channels, merged_channels};
    use super::*;
    use core_foundation::base::{CFGetRetainCount, CFRetain};

    #[test]
    fn a_null_description_is_an_error() {
        assert!(Subscription::open(ptr::null()).is_err());
    }

    /// Dropping gives up the only reference, so the kernel connection closes,
    /// and a sample taken before stays readable. Skips without IOReport.
    #[test]
    fn dropping_a_subscription_releases_it() {
        let Ok(subscription) = merged_channels().and_then(Subscription::open) else {
            return;
        };
        let handle = subscription.handle as CFTypeRef;
        let sample = subscription.sample();
        // SAFETY: `handle` is alive until the matching release below, which
        // this extra reference guarantees across the drop. `sample` is owned
        // here and released once, after its last use.
        let (left, channels) = unsafe {
            CFRetain(handle);
            drop(subscription);
            let left = CFGetRetainCount(handle);
            CFRelease(handle);
            let channels = get_io_channels(sample).len();
            if !sample.is_null() {
                CFRelease(sample as CFTypeRef);
            }
            (left, channels)
        };
        assert_eq!(left, 1, "only the test's own reference may remain");
        assert!(sample.is_null() || channels > 0);
    }
}
