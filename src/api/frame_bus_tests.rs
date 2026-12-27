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

//! Tests for [`FrameBus`]: publish and subscribe, the fresh-collect lock,
//! and the per-frame body cache (issue #503).

use super::*;
use crate::api::handlers::snapshot::SectionFilter;
use crate::device::process_list::ProcessPolicy;
use crate::snapshot::Snapshot;

fn make_snapshot(host: &str) -> Snapshot {
    Snapshot {
        schema: 1,
        timestamp: "2026-04-20T00:00:00Z".to_string(),
        hostname: host.to_string(),
        gpus: None,
        cpus: None,
        memory: None,
        chassis: None,
        processes: None,
        storage: None,
        errors: Vec::new(),
    }
}

#[tokio::test]
async fn publish_updates_latest_and_increments_seq() {
    let bus = FrameBus::new(Duration::from_secs(3), ProcessPolicy::default());
    assert!(bus.latest().await.is_none());
    let seq = bus.publish(make_snapshot("h1")).await;
    assert_eq!(seq, 1);
    let latest = bus.latest().await.expect("latest must be present");
    assert_eq!(latest.snapshot.hostname, "h1");
    assert_eq!(latest.seq, 1);
    let seq2 = bus.publish(make_snapshot("h2")).await;
    assert_eq!(seq2, 2);
}

#[tokio::test]
async fn subscribers_receive_published_frames() {
    let bus = FrameBus::new(Duration::from_secs(3), ProcessPolicy::default());
    let mut rx = bus.subscribe();
    assert_eq!(bus.subscriber_count(), 1);
    bus.publish(make_snapshot("rx-host")).await;
    let frame = rx.recv().await.expect("receiver must get the frame");
    assert_eq!(frame.snapshot.hostname, "rx-host");
    assert_eq!(frame.seq, 1);
}

#[tokio::test]
async fn dropping_receiver_releases_slot() {
    let bus = FrameBus::new(Duration::from_secs(3), ProcessPolicy::default());
    let rx = bus.subscribe();
    assert_eq!(bus.subscriber_count(), 1);
    drop(rx);
    assert_eq!(bus.subscriber_count(), 0);
}

/// Regression for the security review of #193: the fresh-collect
/// lock must serialize concurrent `/snapshot` callers so a burst
/// cannot saturate the Tokio blocking pool. We cannot easily assert
/// "only one collect ran" without touching hardware, but we can
/// observe that a task holding the guard blocks a second caller
/// until the guard drops.
#[tokio::test]
async fn fresh_collect_lock_serializes_callers() {
    let bus = FrameBus::new(Duration::from_secs(3), ProcessPolicy::default());
    let guard = bus.lock_fresh_collect().await;

    // Spawn a second acquirer and race it with a short sleep. If the
    // lock is serializing correctly, the spawned task will not
    // resolve until we drop `guard` below.
    let bus2 = bus.clone();
    let handle = tokio::spawn(async move {
        let _g = bus2.lock_fresh_collect().await;
    });

    // Give the second task a moment to try to acquire.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        !handle.is_finished(),
        "second lock_fresh_collect caller should block while first guard is held"
    );

    drop(guard);
    handle
        .await
        .expect("second caller must complete once the guard is released");
}

fn default_filter() -> SectionFilter {
    SectionFilter::default_http()
}

fn serializations(bus: &FrameBus) -> usize {
    bus.inner.probe.started.load(Ordering::SeqCst)
}

/// Wait until `bus` has started `count` serializations.
async fn serializations_started(bus: &FrameBus, count: usize) {
    let started = async {
        while serializations(bus) < count {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), started)
        .await
        .expect("a serialization starts");
}

/// Ten receivers of one frame on the same filter cost one serialization
/// and share one body. Before issue #503 each receiver converted and
/// serialized the snapshot itself.
#[tokio::test(flavor = "current_thread")]
async fn ten_receivers_of_one_frame_share_one_serialization() {
    let bus = FrameBus::new(Duration::from_secs(3), ProcessPolicy::default());
    let mut receivers: Vec<_> = (0..10).map(|_| bus.subscribe()).collect();
    bus.publish(make_snapshot("shared")).await;

    let before = serializations(&bus);
    let mut bodies = Vec::new();
    for rx in &mut receivers {
        let frame = rx.recv().await.expect("frame");
        bodies.push(
            bus.body_for(&frame, &default_filter(), false)
                .await
                .expect("body"),
        );
    }
    assert_eq!(serializations(&bus) - before, 1);
    for body in &bodies {
        assert!(
            Arc::ptr_eq(body, &bodies[0]),
            "receivers must share the body"
        );
    }
    assert!(bodies[0].contains("\"hostname\":\"shared\""));
}

/// The cache is keyed by filter and pretty flag, and replaced by the next
/// frame.
#[tokio::test(flavor = "current_thread")]
async fn body_cache_is_keyed_by_filter_and_pretty_and_reset_per_frame() {
    let bus = FrameBus::new(Duration::from_secs(3), ProcessPolicy::default());
    bus.publish(make_snapshot("one")).await;
    let first = bus.latest().await.expect("frame");

    let gpu_only = SectionFilter {
        cpu: false,
        memory: false,
        chassis: false,
        ..default_filter()
    };
    let before = serializations(&bus);
    let compact = bus
        .body_for(&first, &default_filter(), false)
        .await
        .unwrap();
    let pretty = bus.body_for(&first, &default_filter(), true).await.unwrap();
    let other = bus.body_for(&first, &gpu_only, false).await.unwrap();
    assert_eq!(serializations(&bus) - before, 3, "three distinct keys");
    assert!(!Arc::ptr_eq(&compact, &pretty));
    assert!(pretty.contains('\n') && !compact.contains('\n'));
    for _ in 0..3 {
        assert!(Arc::ptr_eq(
            &compact,
            &bus.body_for(&first, &default_filter(), false)
                .await
                .unwrap()
        ));
        assert!(Arc::ptr_eq(
            &other,
            &bus.body_for(&first, &gpu_only, false).await.unwrap()
        ));
    }
    assert_eq!(
        serializations(&bus) - before,
        3,
        "repeat lookups are cache hits"
    );

    // A new frame replaces the cache.
    bus.publish(make_snapshot("two")).await;
    let second = bus.latest().await.expect("frame");
    let body = bus
        .body_for(&second, &default_filter(), false)
        .await
        .unwrap();
    assert!(body.contains("\"hostname\":\"two\""));
    assert_eq!(serializations(&bus) - before, 4);

    // A lagging subscriber still gets the right body for its older frame,
    // without evicting the newest frame's entries.
    let stale = bus
        .body_for(&first, &default_filter(), false)
        .await
        .unwrap();
    assert!(stale.contains("\"hostname\":\"one\""));
    assert!(Arc::ptr_eq(
        &body,
        &bus.body_for(&second, &default_filter(), false)
            .await
            .unwrap()
    ));
}

/// Callers that ask for one key at the same time cost one serialization and
/// get the same body, and the only async worker stays free while the blocking
/// pool works on it (issue #577).
#[tokio::test(flavor = "current_thread")]
async fn concurrent_callers_of_one_key_share_one_serialization() {
    let bus = FrameBus::new(Duration::from_secs(3), ProcessPolicy::default());
    bus.publish(make_snapshot("concurrent")).await;
    let frame = bus.latest().await.expect("frame");

    let hold = bus.inner.probe.hold.lock().await;
    let callers: Vec<_> = (0..8)
        .map(|_| {
            let (bus, frame) = (bus.clone(), frame.clone());
            tokio::spawn(async move { bus.body_for(&frame, &default_filter(), false).await })
        })
        .collect();
    // This runs on the same thread as the callers, so it would never get here
    // if one of them serialized on the worker.
    serializations_started(&bus, 1).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(callers.iter().all(|caller| !caller.is_finished()));
    drop(hold);

    let mut bodies = Vec::new();
    for caller in callers {
        bodies.push(caller.await.unwrap().expect("body"));
    }
    assert!(bodies.iter().all(|body| Arc::ptr_eq(body, &bodies[0])));
    assert_eq!(serializations(&bus), 1);
}

/// A client that disconnects drops the future that asked first. The callers
/// waiting for the same key still get the body, from the same serialization.
#[tokio::test(flavor = "current_thread")]
async fn a_disconnecting_client_does_not_lose_the_body_others_wait_for() {
    let bus = FrameBus::new(Duration::from_secs(3), ProcessPolicy::default());
    bus.publish(make_snapshot("disconnect")).await;
    let frame = bus.latest().await.expect("frame");
    let ask = || {
        let (bus, frame) = (bus.clone(), frame.clone());
        tokio::spawn(async move { bus.body_for(&frame, &default_filter(), false).await })
    };

    let hold = bus.inner.probe.hold.lock().await;
    let first = ask();
    serializations_started(&bus, 1).await;
    let waiting = ask();
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    drop(hold);

    let body = tokio::time::timeout(Duration::from_secs(10), waiting)
        .await
        .expect("the waiter must not hang")
        .unwrap()
        .expect("body");
    assert!(body.contains("\"hostname\":\"disconnect\""));
    assert_eq!(serializations(&bus), 1);
}

/// A finished body is handed out without the lock of the caller that fills it:
/// queueing for that lock halved the throughput of concurrent requests.
#[tokio::test(flavor = "current_thread")]
async fn a_finished_body_is_read_without_the_fill_lock() {
    let bus = FrameBus::new(Duration::from_secs(3), ProcessPolicy::default());
    bus.publish(make_snapshot("finished")).await;
    let frame = bus.latest().await.expect("frame");
    let filter = default_filter();
    let body = bus.body_for(&frame, &filter, false).await.expect("body");

    let cell = bus.body_cell(frame.seq, filter, false).expect("cell");
    let _filling = cell.filling.lock().await;
    let again = tokio::time::timeout(
        Duration::from_secs(10),
        bus.body_for(&frame, &filter, false),
    )
    .await
    .expect("a finished body must not wait for the lock")
    .expect("body");
    assert!(Arc::ptr_eq(&body, &again));
}

/// Requests for many different bodies occupy a few threads of the blocking
/// pool, which the device readers use as well. A client that disconnects while
/// its request waits leaves no work behind.
#[tokio::test(flavor = "current_thread")]
async fn only_a_few_bodies_are_serialized_at_a_time() {
    let bus = FrameBus::new(Duration::from_secs(3), ProcessPolicy::default());
    bus.publish(make_snapshot("many-keys")).await;
    let frame = bus.latest().await.expect("frame");

    let hold = bus.inner.probe.hold.lock().await;
    let clients: Vec<_> = (1..=12_u8)
        .map(|sections| {
            let filter = SectionFilter {
                gpu: sections & 1 != 0,
                cpu: sections & 2 != 0,
                memory: sections & 4 != 0,
                chassis: sections & 8 != 0,
                ..default_filter()
            };
            let (bus, frame) = (bus.clone(), frame.clone());
            tokio::spawn(async move { bus.body_for(&frame, &filter, false).await })
        })
        .collect();
    serializations_started(&bus, MAX_PARALLEL_BODIES).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(serializations(&bus), MAX_PARALLEL_BODIES);

    clients.iter().for_each(|client| client.abort());
    for client in clients {
        assert!(client.await.unwrap_err().is_cancelled());
    }
    drop(hold);
    // This one waits for a slot, so the abandoned ones would have run first.
    let limit = Duration::from_secs(10);
    tokio::time::timeout(limit, bus.body_for(&frame, &default_filter(), false))
        .await
        .expect("a slot becomes free")
        .expect("body");
    assert_eq!(serializations(&bus), MAX_PARALLEL_BODIES + 1);
}

/// The bodies of a frame are dropped when the next one is published, not when
/// a client asks for the next one, which may never happen.
#[tokio::test(flavor = "current_thread")]
async fn publishing_drops_the_bodies_of_the_previous_frame() {
    let bus = FrameBus::new(Duration::from_secs(3), ProcessPolicy::default());
    bus.publish(make_snapshot("one")).await;
    let frame = bus.latest().await.expect("frame");
    let body = bus.body_for(&frame, &default_filter(), false).await;
    let body = Arc::downgrade(&body.expect("body"));
    assert!(
        body.upgrade().is_some(),
        "cached while the frame is current"
    );
    bus.publish(make_snapshot("two")).await;
    assert!(body.upgrade().is_none());
}

/// A serialization in progress for one key must not block other keys: the
/// global cache lock is only held to fetch the per-key cell. If the one in
/// progress goes away, a waiter takes over.
#[tokio::test(flavor = "current_thread")]
async fn different_keys_do_not_block_each_other() {
    let bus = FrameBus::new(Duration::from_secs(3), ProcessPolicy::default());
    bus.publish(make_snapshot("parallel")).await;
    let frame = bus.latest().await.expect("frame");
    let gpu_only = SectionFilter {
        cpu: false,
        memory: false,
        chassis: false,
        ..default_filter()
    };

    // Hold the cell of the default key, as a slow serialization would.
    let cell = bus
        .body_cell(frame.seq, default_filter(), false)
        .expect("cell");
    let slow = cell.filling.lock().await;

    let limit = Duration::from_secs(10);
    tokio::time::timeout(limit, bus.body_for(&frame, &gpu_only, false))
        .await
        .expect("another key must not wait for the held cell")
        .unwrap();

    let filter = default_filter();
    let mut same_key = std::pin::pin!(bus.body_for(&frame, &filter, false));
    let wait = Duration::from_millis(20);
    assert!(tokio::time::timeout(wait, &mut same_key).await.is_err());
    drop(slow);
    tokio::time::timeout(limit, same_key)
        .await
        .expect("a waiter takes over")
        .unwrap();
}
