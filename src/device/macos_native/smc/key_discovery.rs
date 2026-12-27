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

//! Keeping the temperature keys that a scan of the SMC key table found.
//!
//! The keys of a machine do not change, so one good scan is enough. A scan
//! over a failing connection can miss some or all of them, and must not
//! decide what is read for the rest of the process.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::device::readers::common_cache::RetryGate;

/// How long after a scan that is not final the next one may run.
const RESCAN_INTERVAL: Duration = Duration::from_secs(60);

/// Longest delay between scans of a table that was read without errors and
/// holds no known sensor. Such a scan reads the whole table.
const NO_SENSOR_MAX_BACKOFF: Duration = Duration::from_secs(3600);

/// Discovered temperature keys (CPU keys, GPU keys)
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct DiscoveredTempKeys {
    pub(super) cpu_keys: Vec<String>,
    pub(super) gpu_keys: Vec<String>,
}

impl DiscoveredTempKeys {
    fn is_empty(&self) -> bool {
        self.cpu_keys.is_empty() && self.gpu_keys.is_empty()
    }
}

#[derive(Default)]
struct State {
    keys: Option<Arc<DiscoveredTempKeys>>,
    /// Whether `keys` are final. They are not after a scan with failed reads.
    confirmed: bool,
}

/// The keys of this machine, shared by every connection.
pub(super) struct KeyDiscovery {
    state: Mutex<State>,
    gate: RetryGate,
}

impl KeyDiscovery {
    pub(super) const fn new() -> Self {
        Self {
            state: Mutex::new(State {
                keys: None,
                confirmed: false,
            }),
            gate: RetryGate::new(),
        }
    }

    /// The known keys, or those `scan` finds. `scan` returns the keys and the
    /// number of reads that failed.
    ///
    /// Keys from a scan with failed reads are used, but looked for again
    /// after [`RESCAN_INTERVAL`], and are final once a second scan finds the
    /// same ones.
    pub(super) fn get_or_scan(
        &self,
        now: Instant,
        scan: impl FnOnce() -> (DiscoveredTempKeys, u32),
    ) -> Option<Arc<DiscoveredTempKeys>> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.confirmed || self.gate.is_blocked(now) {
            return state.keys.clone();
        }
        let (found, failed_reads) = scan();
        if found.is_empty() {
            if failed_reads == 0 {
                self.gate
                    .fail_with_backoff(now, RESCAN_INTERVAL, NO_SENSOR_MAX_BACKOFF);
            } else {
                self.gate.fail(now, RESCAN_INTERVAL);
            }
            return state.keys.clone();
        }
        state.confirmed = failed_reads == 0 || state.keys.as_deref() == Some(&found);
        if !state.confirmed {
            self.gate.fail(now, RESCAN_INTERVAL);
        }
        state.keys = Some(Arc::new(found));
        state.keys.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// Drives one discovery with scripted scans.
    struct Script {
        discovery: KeyDiscovery,
        start: Instant,
        scans: Cell<u32>,
    }

    impl Script {
        fn new() -> Self {
            Self {
                discovery: KeyDiscovery::new(),
                start: Instant::now(),
                scans: Cell::new(0),
            }
        }

        /// The keys in use `secs` in, when a scan then would find `names`.
        fn at(&self, secs: u64, names: &[&str], failed_reads: u32) -> Vec<String> {
            self.discovery
                .get_or_scan(self.start + Duration::from_secs(secs), || {
                    self.scans.set(self.scans.get() + 1);
                    let keys = DiscoveredTempKeys {
                        cpu_keys: names.iter().map(|name| name.to_string()).collect(),
                        gpu_keys: Vec::new(),
                    };
                    (keys, failed_reads)
                })
                .map(|keys| keys.cpu_keys.clone())
                .unwrap_or_default()
        }
    }

    /// A scan over a failing connection finds nothing, and must not decide
    /// that for the rest of the process.
    #[test]
    fn an_empty_scan_is_not_kept_and_not_repeated_at_once() {
        let script = Script::new();
        assert!(script.at(0, &[], 1).is_empty());
        assert!(script.at(59, &["Tp01"], 0).is_empty());
        assert_eq!(script.scans.get(), 1, "no second scan inside the interval");

        assert_eq!(script.at(60, &["Tp01"], 0), ["Tp01"]);
        assert_eq!(script.at(10_000, &[], 0), ["Tp01"]);
        assert_eq!(script.scans.get(), 2, "a clean scan with keys is final");
    }

    #[test]
    fn a_partial_scan_is_final_only_when_repeated() {
        let script = Script::new();
        assert_eq!(script.at(0, &["Tp01"], 3), ["Tp01"]);
        assert_eq!(script.at(59, &["Tp01", "Tp02"], 0), ["Tp01"]);
        assert_eq!(script.at(60, &["Tp01", "Tp02"], 1), ["Tp01", "Tp02"]);
        assert_eq!(script.at(120, &[], 5), ["Tp01", "Tp02"], "kept meanwhile");
        assert_eq!(script.at(180, &["Tp01", "Tp02"], 1), ["Tp01", "Tp02"]);
        assert_eq!(script.scans.get(), 4);

        script.at(10_000, &["Tp03"], 0);
        assert_eq!(script.scans.get(), 4, "two scans agreed");
    }

    /// A table without a known sensor is read in full by every scan.
    #[test]
    fn a_table_without_sensors_is_scanned_less_and_less() {
        let script = Script::new();
        let mut scanned_at = Vec::new();
        for minute in 0..=300 {
            let before = script.scans.get();
            script.at(minute * 60, &[], 0);
            if script.scans.get() > before {
                scanned_at.push(minute);
            }
        }
        assert_eq!(scanned_at, [0, 1, 3, 7, 15, 31, 63, 123, 183, 243]);
    }
}
