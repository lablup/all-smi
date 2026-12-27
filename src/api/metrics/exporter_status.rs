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

//! Exporter self-description: the baseline every scrape carries
//! (issue #324).
//!
//! Every other exporter in [`crate::api::metrics`] self-filters, so a host
//! with no devices, or a process whose first collection cycle has not
//! landed yet, used to render a byte-empty `/metrics` body with a
//! `200 OK`. A scrape that lands in that window is recorded by Prometheus
//! as a *successful* scrape with zero samples, which is a silent hole in
//! the series rather than a failed target: it does not alert.
//!
//! This exporter is the one that never self-filters. It emits two
//! families unconditionally, from the very first request:
//!
//! * `all_smi_up` — `0` until the first collection cycle has written into
//!   `AppState`, `1` while cycles complete, and `0` again once they stop
//!   (issue #572). This is what lets a consumer tell
//!   "up but not ready" apart from "up with nothing to report", which
//!   previously were the same zero bytes.
//! * `all_smi_build_info` — the constant-`1` build-info idiom used by
//!   `node_exporter` (`node_exporter_build_info`) and Prometheus itself
//!   (`prometheus_build_info`): the interesting content is in the labels,
//!   and `version` is joinable onto any other series with
//!   `* on (instance) group_left(version)`.
//!
//! For the live server it also reports on collection itself, from the first
//! completed cycle: when the last one completed, how long it took, and how
//! often each section produced no data (issue #572).
//!
//! `/metrics` keeps answering `200` throughout. Readiness is a separate,
//! explicitly queryable signal at `/-/ready`
//! (see [`crate::api::handlers::ready`]); this exporter is the in-band
//! half of the same contract, for consumers that only ever see a scrape.

use crate::api::collection_health::CollectionStats;
use crate::utils::get_hostname;

use super::{MetricBuilder, MetricExporter};

/// Liveness/readiness gauge. `0` before the first collection cycle and when
/// collection has stalled.
pub const UP_METRIC: &str = "all_smi_up";

/// Constant-`1` build-info gauge. All the content is in the labels.
pub const BUILD_INFO_METRIC: &str = "all_smi_build_info";

pub const LAST_COLLECTION_METRIC: &str = "all_smi_last_collection_timestamp_seconds";
pub const COLLECTION_DURATION_METRIC: &str = "all_smi_collection_duration_seconds";
pub const SECTION_ERRORS_METRIC: &str = "all_smi_collection_section_errors_total";

/// Emits [`UP_METRIC`] and [`BUILD_INFO_METRIC`], and the collection
/// families when there is a completed cycle to report.
pub struct ExporterStatusMetricExporter<'a> {
    /// Whether the collected data is current.
    ready: bool,
    /// `None` outside the live server, which has no collection loop.
    collection: Option<&'a CollectionStats>,
}

impl<'a> ExporterStatusMetricExporter<'a> {
    pub fn new(ready: bool, collection: Option<&'a CollectionStats>) -> Self {
        Self { ready, collection }
    }
}

impl MetricExporter for ExporterStatusMetricExporter<'_> {
    fn export_into(&self, builder: &mut MetricBuilder) {
        // `get_hostname` reads a process-wide `Lazy<String>`, so this is a
        // clone rather than a syscall per scrape. It is also the exact
        // source every device reader uses for its own `instance` /
        // `hostname` labels (e.g. `MemoryInfo.instance`), so these two
        // families join cleanly onto the rest of the exposition instead
        // of introducing a second spelling of the same host.
        let hostname = get_hostname();

        // Label ordering and naming follow the house convention every
        // other exporter in this module uses: `instance` first, then
        // `hostname`. Prometheus supplies its own `instance` target
        // label, but `all-smi view --hosts` scrapes these endpoints
        // directly with no Prometheus in the middle and keys on the
        // exporter-provided one, so omitting it here would make the
        // baseline the only unattributable family in the body.
        let up_labels = [
            ("instance", hostname.as_str()),
            ("hostname", hostname.as_str()),
        ];
        builder
            .help(
                UP_METRIC,
                "1 while the most recent collection cycle is newer than the staleness threshold, \
                 0 before the first cycle and when collection has stalled",
            )
            .type_(UP_METRIC, "gauge")
            .metric(UP_METRIC, &up_labels, u8::from(self.ready));

        // `version` is the label operators actually alert on. `os` and
        // `arch` are compile-time constants and cost nothing, and this
        // is a fleet tool whose whole point is heterogeneous clusters,
        // so "which build is on which kind of box" is a question the
        // exposition should be able to answer on its own. Deliberately
        // no git revision: the crate has no build script that stamps
        // one, and adding one would make otherwise identical builds
        // differ.
        let build_labels = [
            ("instance", hostname.as_str()),
            ("hostname", hostname.as_str()),
            ("version", env!("CARGO_PKG_VERSION")),
            ("os", std::env::consts::OS),
            ("arch", std::env::consts::ARCH),
        ];
        builder
            .help(
                BUILD_INFO_METRIC,
                "Build information for the running all-smi binary; always 1",
            )
            .type_(BUILD_INFO_METRIC, "gauge")
            .metric(BUILD_INFO_METRIC, &build_labels, 1);

        let Some(collection) = self.collection else {
            return;
        };
        let Some(cycle) = collection.last_cycle else {
            return;
        };
        builder
            .help(
                LAST_COLLECTION_METRIC,
                "Unix time at which the most recent collection cycle completed",
            )
            .type_(LAST_COLLECTION_METRIC, "gauge")
            .metric(
                LAST_COLLECTION_METRIC,
                &up_labels,
                format_args!("{:.3}", cycle.completed_at.as_secs_f64()),
            )
            .help(
                COLLECTION_DURATION_METRIC,
                "Wall-clock duration of the most recent collection cycle in seconds",
            )
            .type_(COLLECTION_DURATION_METRIC, "gauge")
            .metric(
                COLLECTION_DURATION_METRIC,
                &up_labels,
                format_args!("{:.3}", cycle.duration.as_secs_f64()),
            )
            .help(
                SECTION_ERRORS_METRIC,
                "Collection cycles in which a section produced no data, by section and failure \
                 kind",
            )
            .type_(SECTION_ERRORS_METRIC, "counter");
        // Every pair from the first cycle on, so that `increase()` sees the
        // first failure.
        for stats in &collection.sections {
            for (kind, count) in stats.errors {
                let labels = [
                    ("instance", hostname.as_str()),
                    ("hostname", hostname.as_str()),
                    ("section", stats.section),
                    ("kind", kind),
                ];
                builder.metric(SECTION_ERRORS_METRIC, &labels, count);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn not_ready_emits_up_zero() {
        let rendered = ExporterStatusMetricExporter::new(false, None).export_metrics();
        assert!(
            rendered.contains("} 0\n"),
            "all_smi_up must be 0 before the first collection cycle: {rendered}"
        );
        assert!(rendered.contains("# TYPE all_smi_up gauge\n"));
        assert!(rendered.contains("all_smi_up{instance="));
    }

    #[test]
    fn ready_emits_up_one() {
        let rendered = ExporterStatusMetricExporter::new(true, None).export_metrics();
        let up_line = rendered
            .lines()
            .find(|l| l.starts_with("all_smi_up{"))
            .expect("all_smi_up sample line");
        assert!(up_line.ends_with(" 1"), "expected up=1, got {up_line}");
    }

    /// The whole point of this exporter: it never self-filters, so the
    /// exposition can never be byte-empty again.
    #[test]
    fn always_emits_something_in_both_states() {
        for ready in [false, true] {
            let rendered = ExporterStatusMetricExporter::new(ready, None).export_metrics();
            assert!(!rendered.is_empty());
            assert!(rendered.contains("all_smi_build_info{"));
        }
    }

    #[test]
    fn build_info_carries_version_os_and_arch() {
        let rendered = ExporterStatusMetricExporter::new(true, None).export_metrics();
        let line = rendered
            .lines()
            .find(|l| l.starts_with("all_smi_build_info{"))
            .expect("build info sample line");
        assert!(
            line.contains(&format!("version=\"{}\"", env!("CARGO_PKG_VERSION"))),
            "missing version label: {line}"
        );
        assert!(line.contains(&format!("os=\"{}\"", std::env::consts::OS)));
        assert!(line.contains(&format!("arch=\"{}\"", std::env::consts::ARCH)));
        assert!(line.ends_with(" 1"), "build info must always be 1: {line}");
    }

    /// Both families must carry the same host identity the device
    /// exporters use, or a dashboard cannot join them.
    #[test]
    fn both_families_share_one_host_identity() {
        let hostname = get_hostname();
        let rendered = ExporterStatusMetricExporter::new(true, None).export_metrics();
        for family in ["all_smi_up{", "all_smi_build_info{"] {
            let line = rendered
                .lines()
                .find(|l| l.starts_with(family))
                .unwrap_or_else(|| panic!("missing {family}"));
            assert!(line.contains(&format!("instance=\"{hostname}\"")), "{line}");
            assert!(line.contains(&format!("hostname=\"{hostname}\"")), "{line}");
        }
    }

    /// HELP and TYPE are part of the contract: dashboards and rules show and
    /// key on them (issue #572).
    #[test]
    fn collection_families_appear_with_the_first_cycle() {
        use crate::api::collection_health::CollectionHealth;
        use crate::snapshot::SnapshotError;
        use std::time::{Duration, SystemTime, UNIX_EPOCH};

        let second = Duration::from_secs(1);
        let health = CollectionHealth::new(second, second, false);
        let stats = health.stats();
        let before = ExporterStatusMetricExporter::new(false, Some(&stats)).export_metrics();
        assert_eq!(
            before,
            ExporterStatusMetricExporter::new(false, None).export_metrics()
        );

        let now = || SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let from = now();
        health.record_tick(Duration::from_millis(1234), &[]);
        let to = now();
        let stats = health.stats();
        let body = ExporterStatusMetricExporter::new(true, Some(&stats)).export_metrics();
        for (name, kind, help) in [
            (
                "all_smi_up",
                "gauge",
                "1 while the most recent collection cycle is newer than the staleness threshold, 0 before the first cycle and when collection has stalled",
            ),
            (
                "all_smi_last_collection_timestamp_seconds",
                "gauge",
                "Unix time at which the most recent collection cycle completed",
            ),
            (
                "all_smi_collection_duration_seconds",
                "gauge",
                "Wall-clock duration of the most recent collection cycle in seconds",
            ),
            (
                "all_smi_collection_section_errors_total",
                "counter",
                "Collection cycles in which a section produced no data, by section and failure kind",
            ),
        ] {
            let head = format!("# HELP {name} {help}\n# TYPE {name} {kind}\n{name}{{instance=");
            assert!(body.contains(&head), "{head}\nmissing in:\n{body}");
        }
        let samples = |name: &str, body: &str| -> Vec<String> {
            let prefix = format!("{name}{{");
            let lines = body.lines().filter(|l| l.starts_with(&prefix));
            lines.map(str::to_string).collect()
        };
        let stamp = &samples("all_smi_last_collection_timestamp_seconds", &body)[0];
        let stamp = stamp.rsplit(' ').next().unwrap();
        assert_eq!(stamp.split_once('.').unwrap().1.len(), 3, "{stamp}");
        let stamp: f64 = stamp.parse().unwrap();
        assert!(stamp >= from.as_secs_f64() - 0.001 && stamp <= to.as_secs_f64() + 0.001);
        assert!(samples("all_smi_collection_duration_seconds", &body)[0].ends_with("} 1.234"));

        // Five sections without `process`, four kinds each.
        let errors = samples("all_smi_collection_section_errors_total", &body);
        assert_eq!(errors.len(), 20, "{body}");
        assert!(errors.iter().all(|l| l.ends_with("} 0")), "{errors:?}");
        assert!(!body.contains("section=\"process\""));

        let error = SnapshotError {
            section: "gpu".to_string(),
            kind: "timeout".to_string(),
            message: String::new(),
        };
        health.record_tick(second, &[error]);
        let stats = health.stats();
        let body = ExporterStatusMetricExporter::new(true, Some(&stats)).export_metrics();
        for line in samples("all_smi_collection_section_errors_total", &body) {
            let failed = line.contains("section=\"gpu\", kind=\"timeout\"}");
            assert!(line.ends_with(if failed { "} 1" } else { "} 0" }), "{line}");
        }
    }
}
