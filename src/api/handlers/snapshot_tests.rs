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

//! Tests for the `/snapshot` stale path (issue #503): wait for the next
//! publish before reading hardware, build the fallback collector once,
//! and reuse a recent fallback result.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use super::{Resolved, SectionFilter, parse_include, resolve_snapshot};
use crate::api::frame_bus::FrameBus;
use crate::device::process_list::{CommandPolicy, ProcessPolicy, ProcessScope};
use crate::device::{ChassisInfo, CpuInfo, GpuInfo, MemoryInfo, ProcessInfo};
use crate::snapshot::{Snapshot, SnapshotCollector};
use crate::storage::info::StorageInfo;

/// Counts how often it is built and how often it collects.
#[derive(Default)]
struct Counters {
    built: AtomicUsize,
    gpu_collects: AtomicUsize,
    storage_collects: AtomicUsize,
    process_collects: AtomicUsize,
}

struct CountingCollector(Arc<Counters>);

impl SnapshotCollector for CountingCollector {
    fn hostname(&self) -> String {
        "fallback".to_string()
    }
    fn collect_gpus(&self) -> Vec<GpuInfo> {
        self.0.gpu_collects.fetch_add(1, Ordering::SeqCst);
        Vec::new()
    }
    fn collect_cpus(&self) -> Vec<CpuInfo> {
        Vec::new()
    }
    fn collect_memory(&self) -> Vec<MemoryInfo> {
        Vec::new()
    }
    fn collect_chassis(&self) -> Vec<ChassisInfo> {
        Vec::new()
    }
    fn collect_processes(&self) -> Vec<ProcessInfo> {
        self.0.process_collects.fetch_add(1, Ordering::SeqCst);
        vec![process_row()]
    }
    fn collect_storage(&self) -> Vec<StorageInfo> {
        self.0.storage_collects.fetch_add(1, Ordering::SeqCst);
        Vec::new()
    }
}

fn process_row() -> ProcessInfo {
    ProcessInfo {
        device_id: 0,
        device_uuid: "GPU-A".to_string(),
        pid: 100,
        process_name: "python".to_string(),
        used_memory: 1024,
        cpu_percent: 1.0,
        memory_percent: 1.0,
        memory_rss: 0,
        memory_vms: 0,
        user: "alice".to_string(),
        state: "R".to_string(),
        start_time: "0".to_string(),
        cpu_time: 0,
        command: "python train.py".to_string(),
        ppid: 1,
        threads: 1,
        uses_gpu: true,
        priority: 20,
        nice_value: 0,
        gpu_utilization: 0.0,
    }
}

fn counting_bus(interval: Duration) -> (FrameBus, Arc<Counters>) {
    counting_bus_with(interval, ProcessPolicy::default())
}

fn counting_bus_with(interval: Duration, policy: ProcessPolicy) -> (FrameBus, Arc<Counters>) {
    let counters = Arc::new(Counters::default());
    let for_factory = counters.clone();
    let bus = FrameBus::with_collector_factory(
        interval,
        Arc::new(move || {
            for_factory.built.fetch_add(1, Ordering::SeqCst);
            Arc::new(CountingCollector(for_factory.clone())) as Arc<dyn SnapshotCollector>
        }),
        policy,
    );
    (bus, counters)
}

fn published(host: &str) -> Snapshot {
    Snapshot {
        schema: 1,
        timestamp: "2026-04-20T00:00:00Z".to_string(),
        hostname: host.to_string(),
        gpus: Some(Vec::new()),
        cpus: Some(Vec::new()),
        memory: Some(Vec::new()),
        chassis: Some(Vec::new()),
        processes: None,
        storage: None,
        errors: Vec::new(),
    }
}

/// A stale request that sees a publish within one interval serves that
/// frame and builds no reader. Before issue #503 it constructed a full
/// collector immediately.
#[tokio::test]
async fn a_stale_request_waits_for_the_next_publish_instead_of_collecting() {
    let (bus, counters) = counting_bus(Duration::from_secs(3));
    assert!(bus.latest().await.is_none());

    let resolver = {
        let bus = bus.clone();
        tokio::spawn(async move { resolve_snapshot(&bus, &SectionFilter::default_http()).await })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!resolver.is_finished(), "the request waits for a publish");
    bus.publish(published("from-the-loop")).await;

    let resolved = tokio::time::timeout(Duration::from_secs(5), resolver)
        .await
        .expect("resolves once a frame is published")
        .expect("task")
        .expect("resolved");
    assert!(matches!(resolved, Resolved::Frame(_)));
    assert_eq!(resolved.snapshot().hostname, "from-the-loop");
    assert_eq!(counters.built.load(Ordering::SeqCst), 0);
    assert_eq!(counters.gpu_collects.load(Ordering::SeqCst), 0);
    assert_eq!(
        bus.subscriber_count(),
        0,
        "the temporary receiver is dropped"
    );
}

/// With no publish for a whole interval the request falls back to a fresh
/// collect. The collector is built once, a second request inside the
/// interval reuses the result, and the fallback never reaches the bus.
#[tokio::test(start_paused = true)]
async fn two_stale_requests_within_an_interval_share_one_fresh_collect() {
    let (bus, counters) = counting_bus(Duration::from_secs(3));
    let filter = SectionFilter::default_http();

    let first = resolve_snapshot(&bus, &filter).await.expect("fallback");
    assert!(matches!(first, Resolved::Fallback(_)));
    assert_eq!(first.snapshot().hostname, "fallback");
    assert_eq!(counters.built.load(Ordering::SeqCst), 1);
    assert_eq!(counters.gpu_collects.load(Ordering::SeqCst), 1);

    let second = resolve_snapshot(&bus, &filter).await.expect("fallback");
    assert!(Arc::ptr_eq(first.snapshot(), second.snapshot()));
    assert_eq!(counters.gpu_collects.load(Ordering::SeqCst), 1);

    // A narrower filter is covered by the kept result.
    let narrower = parse_include(Some("gpu"));
    let third = resolve_snapshot(&bus, &narrower).await.expect("fallback");
    assert!(Arc::ptr_eq(first.snapshot(), third.snapshot()));
    assert_eq!(counters.gpu_collects.load(Ordering::SeqCst), 1);

    // A filter that asks for a section the kept result lacks collects
    // again, with the same collector.
    let wider = parse_include(Some("gpu,storage"));
    let fourth = resolve_snapshot(&bus, &wider).await.expect("fallback");
    assert!(fourth.snapshot().storage.is_some());
    assert_eq!(counters.gpu_collects.load(Ordering::SeqCst), 2);
    assert_eq!(counters.storage_collects.load(Ordering::SeqCst), 1);

    // Once the result is older than the interval it is not reused.
    tokio::time::sleep(Duration::from_secs(4)).await;
    resolve_snapshot(&bus, &filter).await.expect("fallback");
    assert_eq!(counters.gpu_collects.load(Ordering::SeqCst), 3);

    assert_eq!(
        counters.built.load(Ordering::SeqCst),
        1,
        "the fallback collector is built once per process"
    );
    assert!(
        bus.latest().await.is_none(),
        "a fallback snapshot must not be published on the bus"
    );
}

/// A burst of concurrent stale requests collects once.
#[tokio::test(start_paused = true)]
async fn a_burst_of_stale_requests_collects_once() {
    let (bus, counters) = counting_bus(Duration::from_secs(3));
    let tasks: Vec<_> = (0..8)
        .map(|_| {
            let bus = bus.clone();
            tokio::spawn(
                async move { resolve_snapshot(&bus, &SectionFilter::default_http()).await },
            )
        })
        .collect();
    for task in tasks {
        let resolved = task.await.expect("task").expect("resolved");
        assert_eq!(resolved.snapshot().hostname, "fallback");
    }
    assert_eq!(counters.built.load(Ordering::SeqCst), 1);
    assert_eq!(counters.gpu_collects.load(Ordering::SeqCst), 1);
}

/// A fresh published frame is served directly, with no wait.
#[tokio::test]
async fn a_fresh_frame_is_served_without_waiting() {
    let (bus, counters) = counting_bus(Duration::from_secs(3));
    bus.publish(published("fresh")).await;
    let resolved = tokio::time::timeout(
        Duration::from_millis(500),
        resolve_snapshot(&bus, &SectionFilter::default_http()),
    )
    .await
    .expect("no wait for a fresh frame")
    .expect("resolved");
    assert_eq!(resolved.snapshot().hostname, "fresh");
    assert_eq!(counters.built.load(Ordering::SeqCst), 0);
}

/// A collector that cannot be built is the 503 path.
#[tokio::test(start_paused = true)]
async fn a_failed_fallback_is_an_error() {
    let bus = FrameBus::with_collector_factory(
        Duration::from_secs(3),
        Arc::new(|| panic!("no readers (expected by this test)")),
        ProcessPolicy::default(),
    );
    let err = match resolve_snapshot(&bus, &SectionFilter::default_http()).await {
        Ok(_) => panic!("a fallback that cannot build its collector must fail"),
        Err(err) => err,
    };
    assert!(
        err.contains("building the snapshot collector failed"),
        "{err}"
    );
}

/// A server that does not export processes does not export them through the
/// fallback either, whatever the client asks for (issue #566). The response
/// has the shape of a published frame on such a server.
#[tokio::test(start_paused = true)]
async fn the_fallback_honours_a_disabled_process_list() {
    let (bus, counters) = counting_bus(Duration::from_secs(3));
    for include in ["gpu,process", "process"] {
        let filter = parse_include(Some(include));
        assert!(filter.process);
        let resolved = resolve_snapshot(&bus, &filter).await.expect("fallback");
        assert!(matches!(resolved, Resolved::Fallback(_)));
        assert!(resolved.snapshot().processes.is_none(), "{include}");
        assert!(resolved.snapshot().errors.is_empty(), "{include}");
    }
    assert_eq!(counters.process_collects.load(Ordering::SeqCst), 0);
    // The kept result still covers a repeated request.
    assert_eq!(counters.gpu_collects.load(Ordering::SeqCst), 1);
    let again = parse_include(Some("process"));
    let first = resolve_snapshot(&bus, &again).await.expect("fallback");
    let second = resolve_snapshot(&bus, &again).await.expect("fallback");
    assert!(Arc::ptr_eq(first.snapshot(), second.snapshot()));
}

/// With processes enabled the fallback returns the rows, under the same
/// command policy as a published frame.
#[tokio::test(start_paused = true)]
async fn the_fallback_returns_processes_under_the_server_policy() {
    for (command, expected) in [
        (CommandPolicy::Full, "python train.py"),
        (CommandPolicy::Argv0, "python"),
        (CommandPolicy::Omit, ""),
    ] {
        let policy = ProcessPolicy {
            enabled: true,
            scope: ProcessScope::Gpu,
            command,
        };
        let (bus, counters) = counting_bus_with(Duration::from_secs(3), policy);
        let filter = parse_include(Some("gpu,process"));
        let resolved = resolve_snapshot(&bus, &filter).await.expect("fallback");
        let rows = resolved.snapshot().processes.as_ref().expect("rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].command, expected);
        assert_eq!(rows[0].user, "alice");
        assert_eq!(counters.process_collects.load(Ordering::SeqCst), 1);
    }
}

/// Issue #572: a build of the readers that hangs is not started again by the
/// next request, holds no request longer than its limit, and is used once it
/// is done.
#[tokio::test]
async fn a_hanging_collector_build_is_shared_and_bounded() {
    let builds = Arc::new(AtomicUsize::new(0));
    // Building blocks until `release` is dropped.
    let (release, blocked) = std::sync::mpsc::channel::<()>();
    let blocked = std::sync::Mutex::new(blocked);
    let started = builds.clone();
    let interval = Duration::from_millis(50);
    let bus = FrameBus::with_collector_factory(
        interval,
        Arc::new(move || {
            started.fetch_add(1, Ordering::SeqCst);
            let _ = blocked.lock().unwrap().recv();
            Arc::new(CountingCollector(Arc::default())) as Arc<dyn SnapshotCollector>
        }),
        ProcessPolicy::default(),
    );
    let waits = (0..3).map(|_| bus.fallback().collector(Duration::from_millis(100)));
    for waited in futures_util::future::join_all(waits).await {
        let err = waited.err().expect("the build is still running");
        assert!(err.contains("taking longer than 100 ms"), "{err}");
    }

    // A dropped request leaves the build alone.
    let filter = SectionFilter::default_http();
    let dropped = tokio::time::timeout(4 * interval, resolve_snapshot(&bus, &filter)).await;
    assert!(dropped.is_err(), "the request waits for the build");

    // A frame that arrives during the wait is served.
    let resolver = {
        let bus = bus.clone();
        tokio::spawn(async move { resolve_snapshot(&bus, &SectionFilter::default_http()).await })
    };
    tokio::time::sleep(4 * interval).await;
    bus.publish(published("from-the-loop")).await;
    let resolved = resolver.await.expect("task").expect("resolved");
    assert!(matches!(resolved, Resolved::Frame(_)));

    drop(release);
    let built = bus.fallback().collector(Duration::from_secs(20)).await;
    assert_eq!(built.expect("built").hostname(), "fallback");
    assert_eq!(builds.load(Ordering::SeqCst), 1, "one build for all");
}

/// The response is the cached body itself, not a copy made for each request
/// (issue #577).
#[tokio::test]
async fn a_response_shares_the_cached_body() {
    use axum::extract::{Query, State};
    use axum::http::{StatusCode, header};

    let bus = FrameBus::new(Duration::from_secs(60), ProcessPolicy::default());
    bus.publish(published("cached")).await;
    let frame = bus.latest().await.expect("frame");
    for pretty in [false, true] {
        let cached = bus
            .body_for(&frame, &parse_include(None), pretty)
            .await
            .expect("body");
        let query = super::SnapshotQuery {
            include: None,
            pretty: pretty.then(|| "1".to_string()),
        };
        let response = super::snapshot_handler(State(bus.clone()), Query(query)).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&bytes[..], cached.as_bytes());
        assert_eq!(bytes.as_ptr(), cached.as_ptr(), "the body was copied");
    }
}
