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
//
//! Integration tests for the pre-first-collection contract (issue #324).
//!
//! The acceptance criterion these exist for is specifically that the
//! behaviour is pinned *behind the live route with an empty `AppState`*,
//! not just at the renderer in isolation. The renderer-level tests live in
//! `src/api/metrics/render.rs`; a passing renderer test would not have
//! caught a handler that forgot to pass `ready`, nor a router that never
//! mounted `/-/ready`.
//!
//! No hardware readers are involved: the collection loop is simulated by
//! doing what it does at the end of a tick, clearing `AppState::loading`,
//! storing a body, and recording the tick in `CollectionHealth`. The router is
//! the one `run_api_mode` serves.

#![cfg(feature = "cli")]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use all_smi::api::FrameBus;
use all_smi::api::admission::Admission;
use all_smi::api::build_router;
use all_smi::api::collection_health::CollectionHealth;
use all_smi::api::server_state::ApiState;
use all_smi::app_state::AppState;
use all_smi::device::GpuInfo;
use all_smi::device::process_list::ProcessPolicy;
use axum::Router;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::RwLock;
use tokio::time::timeout;

/// Hard ceiling on any single request in this suite. Everything here is
/// in-process against a loopback listener, so a request that takes longer
/// than this is hung, not slow.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// The state the collection loop writes, for a test to write instead.
struct Loop {
    state: Arc<RwLock<AppState>>,
    health: Arc<CollectionHealth>,
}

/// The router of `run_api_mode` before the first collection cycle.
fn router_and_loop() -> (Router, Loop) {
    let interval = Duration::from_secs(3);
    let state = Arc::new(RwLock::new(AppState::default()));
    let health = Arc::new(CollectionHealth::new(interval, 10 * interval, false));
    let bus = FrameBus::new(interval, ProcessPolicy::default());
    let router = build_router(
        ApiState::new(state.clone(), bus, health.clone()),
        &Admission::open(),
    );
    (router, Loop { state, health })
}

async fn spawn_server(router: Router) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    addr
}

/// Issue one HTTP/1.1 GET and return the whole raw response. `Connection:
/// close` means the read terminates at EOF, so there is no framing logic
/// here and no way for the read to hang past `REQUEST_TIMEOUT`.
async fn http_get(addr: SocketAddr, path: &str) -> String {
    let fut = async {
        let mut stream = TcpStream::connect(addr).await.expect("connect");
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("write request");
        let mut buf = String::new();
        stream
            .read_to_string(&mut buf)
            .await
            .expect("read response");
        buf
    };
    timeout(REQUEST_TIMEOUT, fut)
        .await
        .unwrap_or_else(|_| panic!("GET {path} did not complete within {REQUEST_TIMEOUT:?}"))
}

/// Split a raw HTTP response into (status line + headers, body).
fn split_response(raw: &str) -> (&str, &str) {
    raw.split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("malformed HTTP response:\n{raw}"))
}

/// Simulate the collection loop finishing a tick.
async fn complete_collection(simulated: &Loop) {
    // `/metrics` serves the stored body (issue #503).
    let mut state = simulated.state.write().await;
    state.loading = false;
    simulated.health.record_tick(Duration::from_millis(5), &[]);
    all_smi::api::handlers::refresh_metrics_body(&mut state);
}

fn test_gpu() -> GpuInfo {
    GpuInfo {
        uuid: "GPU-A".to_string(),
        time: String::new(),
        name: "Test GPU".to_string(),
        device_type: "GPU".to_string(),
        host_id: "node-1".to_string(),
        hostname: "node-1".to_string(),
        instance: "node-1".to_string(),
        utilization: 12.0,
        ane_utilization: 0.0,
        dla_utilization: None,
        tensorcore_utilization: None,
        temperature: 48,
        used_memory: 1024,
        total_memory: 24576,
        frequency: 500,
        power_consumption: 60.0,
        gpu_core_count: None,
        temperature_threshold_slowdown: None,
        temperature_threshold_shutdown: None,
        temperature_threshold_max_operating: None,
        temperature_threshold_acoustic: None,
        performance_state: None,
        fan_speed_rpm: None,
        numa_node_id: None,
        gsp_firmware_mode: None,
        gsp_firmware_version: None,
        nvlink_remote_devices: Vec::new(),
        gpm_metrics: None,
        detail: Default::default(),
    }
}

/// The value of the one sample of `family`.
fn sample<'a>(body: &'a str, family: &str) -> &'a str {
    let prefix = format!("{family}{{");
    let mut lines = body.lines().filter(|l| l.starts_with(&prefix));
    let line = lines
        .next()
        .unwrap_or_else(|| panic!("no {family} in:\n{body}"));
    assert!(lines.next().is_none(), "one {family} sample:\n{body}");
    line.rsplit(' ').next().unwrap()
}

// ---------------------------------------------------------------------
// /metrics: 200 throughout, never byte-empty.
// ---------------------------------------------------------------------

#[tokio::test]
async fn metrics_is_200_and_non_empty_before_the_first_collection() {
    let (router, _loop) = router_and_loop();
    let addr = spawn_server(router).await;

    let raw = http_get(addr, "/metrics").await;
    let (head, body) = split_response(&raw);

    assert!(
        head.starts_with("HTTP/1.1 200 OK"),
        "/metrics must stay 200 in the pre-first-collection window, got:\n{head}"
    );
    assert!(
        !body.is_empty(),
        "/metrics must never answer 200 with a byte-empty body (issue #324)"
    );
    assert!(
        body.lines().any(|l| l.starts_with("all_smi_up{")),
        "missing all_smi_up baseline:\n{body}"
    );
    assert!(
        body.lines().any(|l| l.starts_with("all_smi_build_info{")),
        "missing all_smi_build_info baseline:\n{body}"
    );
}

#[tokio::test]
async fn metrics_reports_up_zero_then_one_across_the_transition() {
    let (router, simulated) = router_and_loop();
    let addr = spawn_server(router).await;

    let before = http_get(addr, "/metrics").await;
    let (_, body) = split_response(&before);
    let up = body
        .lines()
        .find(|l| l.starts_with("all_smi_up{"))
        .expect("all_smi_up before collection");
    assert!(
        up.ends_with(" 0"),
        "expected all_smi_up 0 before the first cycle, got: {up}"
    );

    complete_collection(&simulated).await;

    let after = http_get(addr, "/metrics").await;
    let (_, body) = split_response(&after);
    let up = body
        .lines()
        .find(|l| l.starts_with("all_smi_up{"))
        .expect("all_smi_up after collection");
    assert!(
        up.ends_with(" 1"),
        "expected all_smi_up 1 after the first cycle, got: {up}"
    );
}

/// The exact regression that motivated the CI workaround in PR #323: a
/// gate matching `^all_smi_` used to race the collection loop. With the
/// baseline in place the pattern matches from the very first request.
#[tokio::test]
async fn an_all_smi_prefixed_line_exists_from_the_first_request() {
    let (router, _loop) = router_and_loop();
    let addr = spawn_server(router).await;

    let raw = http_get(addr, "/metrics").await;
    let (_, body) = split_response(&raw);
    assert!(
        body.lines().any(|l| l.starts_with("all_smi_")),
        "no ^all_smi_ line in the pre-first-collection body:\n{body}"
    );
}

// ---------------------------------------------------------------------
// /-/ready: 503 before, 200 after.
// ---------------------------------------------------------------------

#[tokio::test]
async fn ready_is_503_before_the_first_collection() {
    let (router, _loop) = router_and_loop();
    let addr = spawn_server(router).await;

    let raw = http_get(addr, "/-/ready").await;
    let (head, body) = split_response(&raw);

    assert!(
        head.starts_with("HTTP/1.1 503 Service Unavailable"),
        "/-/ready must be 503 before the first collection cycle, got:\n{head}"
    );
    assert!(
        head.to_ascii_lowercase().contains("retry-after: 1"),
        "503 should advertise Retry-After, got:\n{head}"
    );
    assert!(
        head.to_ascii_lowercase()
            .contains("cache-control: no-store"),
        "a readiness verdict must not be cacheable, got:\n{head}"
    );
    assert!(body.contains("not ready"), "unhelpful 503 body: {body:?}");
}

#[tokio::test]
async fn ready_is_200_after_the_first_collection() {
    let (router, simulated) = router_and_loop();
    let addr = spawn_server(router).await;

    complete_collection(&simulated).await;

    let raw = http_get(addr, "/-/ready").await;
    let (head, body) = split_response(&raw);

    assert!(
        head.starts_with("HTTP/1.1 200 OK"),
        "/-/ready must be 200 once a cycle has completed, got:\n{head}"
    );
    assert!(body.contains("ready"), "unhelpful 200 body: {body:?}");
}

/// `/-/ready` and `all_smi_up` are two views of one predicate. A consumer
/// that gates on one and alerts on the other must never see them
/// disagree, so assert them against each other on both sides of the
/// transition rather than only in isolation.
#[tokio::test]
async fn ready_endpoint_and_up_gauge_never_disagree() {
    let (router, simulated) = router_and_loop();
    let addr = spawn_server(router).await;

    for expect_ready in [false, true] {
        if expect_ready {
            complete_collection(&simulated).await;
        }

        let ready_raw = http_get(addr, "/-/ready").await;
        let (ready_head, _) = split_response(&ready_raw);
        let endpoint_says_ready = ready_head.starts_with("HTTP/1.1 200 OK");

        let metrics_raw = http_get(addr, "/metrics").await;
        let (_, metrics_body) = split_response(&metrics_raw);
        let gauge_says_ready = metrics_body
            .lines()
            .find(|l| l.starts_with("all_smi_up{"))
            .expect("all_smi_up sample")
            .ends_with(" 1");

        assert_eq!(
            endpoint_says_ready, gauge_says_ready,
            "/-/ready and all_smi_up disagreed (expected ready={expect_ready})"
        );
        assert_eq!(endpoint_says_ready, expect_ready);
    }
}

/// Issue #572: data that nothing updates any more is not served as current.
/// Prometheus sees the device series end, the timestamp stays for alerts on
/// its age, and the next tick brings everything back.
#[tokio::test]
async fn a_stalled_collection_is_reported_and_recovers() {
    let (router, simulated) = router_and_loop();
    let addr = spawn_server(router).await;
    simulated.state.write().await.gpu_info = vec![test_gpu()];

    complete_collection(&simulated).await;
    let raw = http_get(addr, "/metrics").await;
    let (_, body) = split_response(&raw);
    assert_eq!(sample(body, "all_smi_up"), "1");
    assert!(body.contains("all_smi_gpu_utilization{"), "{body}");

    // The clock moves, the loop does not.
    tokio::time::pause();
    tokio::time::advance(simulated.health.stale_after()).await;
    tokio::time::resume();

    let raw = http_get(addr, "/metrics").await;
    let (head, body) = split_response(&raw);
    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    assert_eq!(sample(body, "all_smi_up"), "0");
    let last = simulated.health.stats().last_cycle.expect("one cycle");
    assert_eq!(
        sample(body, "all_smi_last_collection_timestamp_seconds"),
        format!("{:.3}", last.completed_at.as_secs_f64())
    );
    for line in body.lines().filter(|l| !l.starts_with('#')) {
        assert!(
            [
                "all_smi_up{",
                "all_smi_build_info{",
                "all_smi_last_collection_timestamp_seconds{",
                "all_smi_collection_duration_seconds{",
                "all_smi_collection_section_errors_total{",
            ]
            .iter()
            .any(|family| line.starts_with(family)),
            "a stale body must not carry device series: {line}"
        );
    }
    let raw = http_get(addr, "/-/ready").await;
    let (head, body) = split_response(&raw);
    assert!(
        head.starts_with("HTTP/1.1 503 Service Unavailable"),
        "{head}"
    );
    let age: u64 = body
        .strip_prefix("all-smi is not ready: the last collection cycle completed more than ")
        .and_then(|rest| rest.strip_suffix(" s ago.\n"))
        .and_then(|age| age.parse().ok())
        .unwrap_or_else(|| panic!("unexpected body: {body:?}"));
    assert!(age >= 36, "{age}");

    complete_collection(&simulated).await;
    let raw = http_get(addr, "/metrics").await;
    let (_, body) = split_response(&raw);
    assert_eq!(sample(body, "all_smi_up"), "1");
    assert!(body.contains("all_smi_gpu_utilization{"), "{body}");
    let raw = http_get(addr, "/-/ready").await;
    assert!(raw.starts_with("HTTP/1.1 200 OK"), "{raw}");
}

/// Issue #572: requests that arrive while the server drains after the loop
/// ended learn why.
#[tokio::test]
async fn an_ended_loop_is_reported() {
    let (router, simulated) = router_and_loop();
    let addr = spawn_server(router).await;
    complete_collection(&simulated).await;
    simulated.health.mark_loop_ended();

    let raw = http_get(addr, "/metrics").await;
    let (head, body) = split_response(&raw);
    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    assert_eq!(sample(body, "all_smi_up"), "0");
    let raw = http_get(addr, "/-/ready").await;
    let (head, body) = split_response(&raw);
    assert!(
        head.starts_with("HTTP/1.1 503 Service Unavailable"),
        "{head}"
    );
    assert_eq!(
        body,
        "all-smi is not ready: the collection loop has stopped.\n"
    );
}

/// An unmounted neighbour of the readiness path must still 404. This
/// guards against someone "fixing" the unusual `/-/` prefix by mounting a
/// wildcard, which would silently answer 200 for typos.
#[tokio::test]
async fn unrelated_paths_are_not_captured_by_the_readiness_route() {
    let (router, _loop) = router_and_loop();
    let addr = spawn_server(router).await;

    let raw = http_get(addr, "/-/healthy").await;
    let (head, _) = split_response(&raw);
    assert!(
        head.starts_with("HTTP/1.1 404"),
        "only /-/ready is mounted; got:\n{head}"
    );
}
