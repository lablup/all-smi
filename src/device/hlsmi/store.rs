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

use std::sync::Mutex;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

use std::time::{Duration, Instant};

use super::parser::{GaudiMetricsData, parse_hlsmi_output};

/// Shortest age at which data stops being reported as current. Same value as
/// the `neuron-monitor` stream.
pub(super) const MIN_STALE_AFTER: Duration = Duration::from_secs(15);

/// The most recent complete hl-smi CSV section and its sequence number.
///
/// Only the newest snapshot is ever read, so the store keeps a single slot
/// instead of a history buffer. `seq` grows by one per push, which lets
/// readers tell whether the slot changed since they last parsed it.
#[derive(Debug, Default)]
struct LatestSnapshot {
    seq: u64,
    /// `seq` of the last `clear`. Parses from before it are obsolete.
    cleared_seq: u64,
    /// The section and when it arrived.
    section: Option<(String, Instant)>,
}

/// The last good parse, after looking at every snapshot up to `seq`.
#[derive(Debug, Default)]
struct ParsedSnapshot {
    seq: u64,
    /// The data and when the section it came from arrived. A later section
    /// that does not parse leaves both alone, so the data still ages out.
    data: Option<(GaudiMetricsData, Instant)>,
}

/// Latest-slot store for hl-smi output.
///
/// The reader thread pushes complete sections; `get_latest_data` parses a
/// section only once, however many collection ticks read it (issue #501).
#[derive(Debug)]
pub struct MetricsStore {
    latest: Mutex<LatestSnapshot>,
    parsed: Mutex<ParsedSnapshot>,
    /// Data older than this is reported as missing.
    stale_after: Duration,
    /// Number of `parse_hlsmi_output` calls, for the reparse tests.
    #[cfg(test)]
    parse_count: AtomicUsize,
}

impl MetricsStore {
    /// Create an empty store with the shortest staleness limit.
    #[cfg(test)]
    pub fn new() -> Self {
        Self::with_stale_after(MIN_STALE_AFTER)
    }

    /// Create an empty store that reports data older than `stale_after` as
    /// missing.
    pub fn with_stale_after(stale_after: Duration) -> Self {
        Self {
            latest: Mutex::default(),
            parsed: Mutex::default(),
            stale_after,
            #[cfg(test)]
            parse_count: AtomicUsize::new(0),
        }
    }

    #[cfg(test)]
    pub(super) fn stale_after(&self) -> Duration {
        self.stale_after
    }

    /// Replace the latest snapshot with a newly completed section.
    pub fn push_section(&self, section: String) {
        self.push_section_at(section, Instant::now());
    }

    /// [`Self::push_section`] for a section that arrived at `now`.
    pub(super) fn push_section_at(&self, section: String, now: Instant) {
        let mut latest = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        latest.seq = latest.seq.wrapping_add(1);
        latest.section = Some((section, now));
    }

    /// When the latest section arrived; `None` when there has been none since
    /// the store was created or cleared.
    pub(super) fn last_push(&self) -> Option<Instant> {
        let latest = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        latest.section.as_ref().map(|(_, at)| *at)
    }

    /// Parse of the latest snapshot.
    ///
    /// A snapshot that was already parsed returns the cached result without
    /// cloning or reparsing it. When the newest section does not parse, the
    /// last good result is returned instead, until it is stale.
    pub fn get_latest_data(&self) -> Result<GaudiMetricsData, Box<dyn std::error::Error>> {
        self.get_latest_data_at(Instant::now())
    }

    /// [`Self::get_latest_data`] as seen at `now`. Stale data is an error but
    /// is kept, and a newer section replaces it.
    pub(super) fn get_latest_data_at(
        &self,
        now: Instant,
    ) -> Result<GaudiMetricsData, Box<dyn std::error::Error>> {
        // Lock order: `parsed` then `latest`. The reader thread only takes
        // `latest`, so this cannot deadlock.
        let mut parsed = self.parsed.lock().unwrap_or_else(|e| e.into_inner());
        let fresh = {
            let latest = self.latest.lock().unwrap_or_else(|e| e.into_inner());
            if parsed.seq < latest.cleared_seq {
                parsed.data = None;
            }
            (latest.seq != parsed.seq).then(|| (latest.seq, latest.section.clone()))
        };

        if let Some((seq, section)) = fresh {
            parsed.seq = seq;
            if let Some((section, received)) = section {
                #[cfg(test)]
                self.parse_count.fetch_add(1, Ordering::Relaxed);
                if let Ok(data) = parse_hlsmi_output(&section) {
                    parsed.data = Some((data, received));
                }
            }
        }

        match &parsed.data {
            None => Err("No hl-smi data available".into()),
            Some((_, received)) if now.saturating_duration_since(*received) > self.stale_after => {
                Err("hl-smi data is stale".into())
            }
            Some((data, _)) => Ok(data.clone()),
        }
    }

    /// Clear all stored data
    pub fn clear(&self) {
        let mut latest = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        latest.seq = latest.seq.wrapping_add(1);
        latest.cleared_seq = latest.seq;
        latest.section = None;
    }

    /// Sections pushed (and clears) so far.
    #[cfg(test)]
    pub(super) fn pushes(&self) -> u64 {
        self.latest.lock().unwrap().seq
    }

    #[cfg(test)]
    fn parse_count(&self) -> usize {
        self.parse_count.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const TWO_DEVICES: &str = "0, 01P4-HL3090A0-18-U4V193-22-07-00, HL-325L, 1.22.1-97ec1a4, 131072 MiB, 672 MiB, 130400 MiB, 226 W, 850 W, 36 C, 0 %\n\
                               1, 01P4-HL3090A0-18-U4V298-03-04-04, HL-325L, 1.22.1-97ec1a4, 131072 MiB, 672 MiB, 130400 MiB, 230 W, 850 W, 39 C, 0 %";

    fn section(uuid: &str) -> String {
        format!(
            "0, {uuid}, HL-325L, 1.22.1, 131072 MiB, 672 MiB, 130400 MiB, 226 W, 850 W, 36 C, 0 %"
        )
    }

    #[test]
    fn unchanged_snapshot_is_parsed_once() {
        let store = MetricsStore::new();
        store.push_section(section("UUID-A"));
        for _ in 0..3 {
            let data = store.get_latest_data().unwrap();
            assert_eq!(data.devices[0].uuid, "UUID-A");
        }
        assert_eq!(store.parse_count(), 1);

        store.push_section(section("UUID-B"));
        assert_eq!(store.get_latest_data().unwrap().devices[0].uuid, "UUID-B");
        assert_eq!(store.get_latest_data().unwrap().devices[0].uuid, "UUID-B");
        assert_eq!(store.parse_count(), 2);
    }

    #[test]
    fn latest_push_wins() {
        let store = MetricsStore::new();
        for i in 0..10 {
            store.push_section(section(&format!("UUID-{i}")));
        }
        assert_eq!(store.get_latest_data().unwrap().devices[0].uuid, "UUID-9");
        assert_eq!(
            store.parse_count(),
            1,
            "intermediate pushes are never parsed"
        );
    }

    #[test]
    fn unparsable_section_keeps_the_last_good_data() {
        let store = MetricsStore::new();
        store.push_section(section("UUID-A"));
        assert!(store.get_latest_data().is_ok());
        store.push_section(section("UUID-B").replacen('0', "x", 1));
        assert_eq!(store.get_latest_data().unwrap().devices[0].uuid, "UUID-A");
        assert_eq!(store.get_latest_data().unwrap().devices[0].uuid, "UUID-A");
        assert_eq!(store.parse_count(), 2, "the bad section is parsed once");
    }

    #[test]
    fn empty_and_cleared_store_report_no_data() {
        let store = MetricsStore::new();
        assert!(store.get_latest_data().is_err());
        store.push_section(section("UUID-A"));
        assert!(store.get_latest_data().is_ok());
        store.clear();
        let error = store.get_latest_data().unwrap_err();
        assert_eq!(error.to_string(), "No hl-smi data available");
        assert_eq!(store.last_push(), None);
    }

    #[test]
    fn data_goes_stale_and_a_newer_push_brings_it_back() {
        let stale_after = Duration::from_secs(20);
        let store = MetricsStore::with_stale_after(stale_after);
        let t0 = Instant::now();
        store.push_section_at(section("UUID-A"), t0);
        assert!(store.get_latest_data_at(t0 + stale_after).is_ok());

        let late = t0 + stale_after + Duration::from_secs(1);
        let error = store.get_latest_data_at(late).unwrap_err();
        assert_eq!(error.to_string(), "hl-smi data is stale");
        assert_eq!(store.last_push(), Some(t0));

        store.push_section_at(section("UUID-B"), late);
        let data = store.get_latest_data_at(late).unwrap();
        assert_eq!(data.devices[0].uuid, "UUID-B");
    }

    #[test]
    fn unparsable_sections_do_not_keep_old_data_alive() {
        let store = MetricsStore::new();
        let t0 = Instant::now();
        store.push_section_at(section("UUID-A"), t0);
        assert!(store.get_latest_data_at(t0).is_ok());

        let late = t0 + MIN_STALE_AFTER + Duration::from_secs(1);
        store.push_section_at(section("UUID-B").replacen('0', "x", 1), late);
        assert!(store.get_latest_data_at(late).is_err());
    }

    #[test]
    fn data_from_before_a_clear_never_comes_back() {
        let store = MetricsStore::new();
        store.push_section(section("UUID-A"));
        assert!(store.get_latest_data().is_ok());
        store.clear();
        store.push_section(section("UUID-B").replacen('0', "x", 1));
        assert!(store.get_latest_data().is_err());
        store.push_section(section("UUID-C"));
        assert_eq!(store.get_latest_data().unwrap().devices[0].uuid, "UUID-C");
    }

    #[test]
    fn concurrent_pushes_and_reads() {
        let store = Arc::new(MetricsStore::new());
        let handles: Vec<_> = (0..5)
            .map(|i| {
                let store = store.clone();
                std::thread::spawn(move || {
                    for j in 0..20 {
                        store.push_section(section(&format!("UUID-{i}-{j}")));
                        let _ = store.get_latest_data();
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(store.latest.lock().unwrap().seq, 100);
        assert!(store.get_latest_data().is_ok());
    }

    #[test]
    fn test_get_latest_data() {
        let store = MetricsStore::new();
        store.push_section(TWO_DEVICES.to_string());

        let data = store.get_latest_data().unwrap();
        assert_eq!(data.devices.len(), 2);
        assert_eq!(data.devices[0].index, 0);
        assert_eq!(data.devices[0].driver_version, "1.22.1");
        assert_eq!(data.devices[1].index, 1);
    }
}
