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

//! Health of the API collection loop (issue #572).
//!
//! `/metrics` serves the body the loop rendered last, so a loop that stopped
//! would otherwise be served as current forever. The loop reports every
//! completed cycle here, and `/metrics` and `/-/ready` ask for a verdict when
//! a request arrives. Both get the same one, so they cannot disagree.
//!
//! A cycle counts as completed even when a section failed in it. Such
//! failures are counted per section and kind and exported as
//! `all_smi_collection_section_errors_total`.

use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::time::Instant;

use crate::snapshot::{ERROR_KINDS, SECTIONS, SnapshotError};

/// Whether the exported data is current, at the moment of asking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Readiness {
    /// No collection cycle has completed yet.
    Starting,
    Ready,
    /// The last cycle completed `age` ago, longer than a cycle may take.
    Stale {
        age: Duration,
    },
    /// The collection loop is gone and the process is about to exit.
    LoopEnded,
}

/// The most recent completed collection cycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CollectionCycle {
    /// When it completed, since the Unix epoch.
    pub completed_at: Duration,
    /// How long it took.
    pub duration: Duration,
}

/// Failures of one collected section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SectionStats {
    /// `gpu`, `cpu`, `memory`, `chassis`, `process`, or `storage`.
    pub section: &'static str,
    /// The section produced no data in the most recent cycle.
    pub failed: bool,
    /// Cycles without data so far, for every failure kind.
    pub errors: [(&'static str, u64); ERROR_KINDS.len()],
}

/// What the exporter reports about collection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CollectionStats {
    /// `None` before the first completed cycle.
    pub last_cycle: Option<CollectionCycle>,
    /// One entry per section the server collects.
    pub sections: Vec<SectionStats>,
}

impl CollectionStats {
    /// Whether `section` produced no data in the most recent cycle.
    pub(crate) fn section_failed(&self, section: &str) -> bool {
        self.sections
            .iter()
            .any(|stats| stats.section == section && stats.failed)
    }
}

struct Inner {
    /// Monotonic counterpart of [`CollectionCycle::completed_at`].
    completed: Option<Instant>,
    loop_ended: bool,
    stats: CollectionStats,
}

/// Written by the collection loop and its supervisor, read by the handlers.
pub struct CollectionHealth {
    stale_after: Duration,
    inner: Mutex<Inner>,
}

impl CollectionHealth {
    /// Data is stale `section_timeout + 2 * interval` after a cycle. The one
    /// long cycle in which a section first hangs stays below that.
    pub fn new(interval: Duration, section_timeout: Duration, processes_enabled: bool) -> Self {
        let sections = SECTIONS
            .into_iter()
            .filter(|section| processes_enabled || *section != "process")
            .map(|section| SectionStats {
                section,
                failed: false,
                errors: ERROR_KINDS.map(|kind| (kind, 0)),
            })
            .collect();
        Self {
            stale_after: section_timeout.saturating_add(interval.saturating_mul(2)),
            inner: Mutex::new(Inner {
                completed: None,
                loop_ended: false,
                stats: CollectionStats {
                    last_cycle: None,
                    sections,
                },
            }),
        }
    }

    /// How old the last completed cycle may get before its data is stale.
    pub fn stale_after(&self) -> Duration {
        self.stale_after
    }

    /// A cycle completed after `duration`; `errors` are its failed sections.
    pub fn record_tick(&self, duration: Duration, errors: &[SnapshotError]) {
        let completed_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let mut inner = self.lock();
        inner.completed = Some(Instant::now());
        inner.stats.last_cycle = Some(CollectionCycle {
            completed_at,
            duration,
        });
        for stats in &mut inner.stats.sections {
            stats.failed = false;
            for error in errors.iter().filter(|e| e.section == stats.section) {
                stats.failed = true;
                for (kind, count) in &mut stats.errors {
                    *count += u64::from(*kind == error.kind);
                }
            }
        }
    }

    /// The loop is gone. There is no way back from this.
    pub fn mark_loop_ended(&self) {
        self.lock().loop_ended = true;
    }

    /// The verdict `/metrics` and `/-/ready` answer with.
    pub fn readiness(&self) -> Readiness {
        let inner = self.lock();
        if inner.loop_ended {
            return Readiness::LoopEnded;
        }
        match inner.completed.map(|completed| completed.elapsed()) {
            None => Readiness::Starting,
            Some(age) if age >= self.stale_after => Readiness::Stale { age },
            Some(_) => Readiness::Ready,
        }
    }

    /// The figures to export.
    pub fn stats(&self) -> CollectionStats {
        self.lock().stats.clone()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERVAL: Duration = Duration::from_secs(3);
    const SECTION_TIMEOUT: Duration = Duration::from_secs(30);

    fn error(section: &str, kind: &str) -> SnapshotError {
        SnapshotError {
            section: section.to_string(),
            kind: kind.to_string(),
            message: String::new(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn readiness_follows_the_last_completed_cycle() {
        let health = CollectionHealth::new(INTERVAL, SECTION_TIMEOUT, true);
        assert_eq!(health.stale_after(), Duration::from_secs(36));
        assert_eq!(health.readiness(), Readiness::Starting);
        tokio::time::advance(Duration::from_secs(3600)).await;
        assert_eq!(health.readiness(), Readiness::Starting);

        // A cycle with a failed section is a completed cycle.
        health.record_tick(INTERVAL, &[error("gpu", "timeout")]);
        assert_eq!(health.readiness(), Readiness::Ready);
        tokio::time::advance(Duration::from_secs(35)).await;
        assert_eq!(health.readiness(), Readiness::Ready);
        tokio::time::advance(Duration::from_secs(1)).await;
        let age = Duration::from_secs(36);
        assert_eq!(health.readiness(), Readiness::Stale { age });

        health.record_tick(INTERVAL, &[]);
        assert_eq!(health.readiness(), Readiness::Ready);

        health.mark_loop_ended();
        assert_eq!(health.readiness(), Readiness::LoopEnded);
        health.record_tick(INTERVAL, &[]);
        assert_eq!(health.readiness(), Readiness::LoopEnded);
    }

    #[test]
    fn failures_are_counted_per_section_and_kind() {
        let health = CollectionHealth::new(INTERVAL, SECTION_TIMEOUT, false);
        let count = |section: &str, kind: &str| {
            let stats = health.stats();
            let entry = stats.sections.iter().find(|s| s.section == section);
            entry.map(|s| s.errors.iter().find(|(k, _)| *k == kind).unwrap().1)
        };
        assert_eq!(count("gpu", "timeout"), Some(0));
        assert_eq!(count("process", "timeout"), None, "not collected");

        health.record_tick(INTERVAL, &[error("gpu", "timeout")]);
        assert!(health.stats().section_failed("gpu"));
        assert!(!health.stats().section_failed("cpu"));
        health.record_tick(INTERVAL, &[error("gpu", "busy"), error("cpu", "panic")]);
        health.record_tick(INTERVAL, &[error("gpu", "busy")]);
        assert_eq!(count("gpu", "timeout"), Some(1));
        assert_eq!(count("gpu", "busy"), Some(2));
        assert_eq!(count("cpu", "panic"), Some(1));
        assert_eq!(count("memory", "busy"), Some(0));

        health.record_tick(INTERVAL, &[]);
        assert!(!health.stats().section_failed("gpu"));
        assert_eq!(count("gpu", "busy"), Some(2));
    }

    #[test]
    fn an_extreme_interval_does_not_overflow_the_threshold() {
        let health = CollectionHealth::new(Duration::MAX, SECTION_TIMEOUT, true);
        assert_eq!(health.stale_after(), Duration::MAX);
    }
}
