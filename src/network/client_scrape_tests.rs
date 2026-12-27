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

//! Scrape-tick latency bounds and per-host backoff (issue #500), and the
//! limits on what a monitored host is trusted with (issue #576).
//!
//! Every server here is a local listener; the time margins are several
//! times the configured timeouts so the assertions do not depend on
//! scheduler jitter.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::{Router, routing::get};
use tokio::sync::Semaphore;

use super::{ClientOptions, NetworkClient};
use crate::app_state::ConnectionStatus;
use crate::common::http_hosts::http_host_identifier;
use crate::network::host_backoff::ScrapeTimeouts;

const METRICS: &str = r#"
all_smi_gpu_info{gpu="Healthy GPU",instance="node-ok",gpu_uuid="GPU-OK",gpu_index="0",type="GPU"} 1
all_smi_gpu_memory_total_bytes{gpu="Healthy GPU",instance="node-ok",gpu_uuid="GPU-OK",gpu_index="0"} 17179869184
all_smi_gpu_utilization{gpu="Healthy GPU",instance="node-ok",gpu_uuid="GPU-OK",gpu_index="0"} 42
"#;

async fn spawn_healthy_server() -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = Router::new().route("/metrics", get(|| async { METRICS }));
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    addr
}

/// A listener that accepts connections and never writes a byte, counting
/// every accept. Accepted sockets are held open for the test's lifetime.
async fn spawn_hung_server() -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepts = Arc::new(AtomicUsize::new(0));
    let counter = accepts.clone();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            held.push(socket);
        }
    });
    (addr, accepts)
}

fn status_for<'a>(statuses: &'a [ConnectionStatus], host: &str) -> &'a ConnectionStatus {
    let host_id = http_host_identifier(host);
    statuses
        .iter()
        .find(|s| s.host_id == host_id)
        .unwrap_or_else(|| panic!("no status for {host}: {statuses:?}"))
}

/// State a closed localhost port reports. Windows retries a refused
/// connect for about two seconds, longer than the test connect timeout,
/// so there the attempt ends as a timeout instead of a refusal.
fn refused_port_state() -> &'static str {
    if cfg!(windows) {
        "timeout"
    } else {
        "disconnected"
    }
}

fn short_timeouts() -> ScrapeTimeouts {
    ScrapeTimeouts {
        connect: Duration::from_millis(200),
        request: Duration::from_millis(300),
        budget: Duration::from_secs(1),
    }
}

#[tokio::test]
async fn hung_host_times_out_then_backs_off_without_delaying_the_tick() {
    let healthy = format!("http://{}", spawn_healthy_server().await);
    let (hung_addr, accepts) = spawn_hung_server().await;
    let hung = format!("http://{hung_addr}");
    let hosts = vec![healthy.clone(), hung.clone()];
    let client = NetworkClient::with_timeouts(short_timeouts());
    let semaphore = Arc::new(Semaphore::new(8));

    for tick in 1..=2u32 {
        let data = client.fetch_remote_metrics(&hosts, &semaphore).await;
        assert_eq!(data.connection_statuses.len(), 2, "tick {tick}");
        assert!(
            data.gpu_info.iter().any(|gpu| gpu.uuid == "GPU-OK"),
            "tick {tick}: healthy host's GPU must still be returned"
        );
        assert!(status_for(&data.connection_statuses, &healthy).is_connected);
        let status = status_for(&data.connection_statuses, &hung);
        assert!(!status.is_connected, "tick {tick}");
        assert_eq!(
            status.connection_state.as_deref(),
            Some("timeout"),
            "tick {tick}"
        );
        assert_eq!(status.consecutive_failures, tick, "tick {tick}");
    }
    // A timed-out attempt is not retried: one connection per tick.
    let accepts_before = accepts.load(Ordering::SeqCst);
    assert_eq!(accepts_before, 2);

    let started = Instant::now();
    let data = client.fetch_remote_metrics(&hosts, &semaphore).await;
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(250),
        "a tick with the dead host in backoff took {elapsed:?}"
    );
    let status = status_for(&data.connection_statuses, &hung);
    assert!(!status.is_connected);
    assert_eq!(status.connection_state.as_deref(), Some("backing-off"));
    assert_eq!(status.consecutive_failures, 2);
    assert!(
        status
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("2 consecutive failures")),
        "{status:?}"
    );
    assert!(data.gpu_info.iter().any(|gpu| gpu.uuid == "GPU-OK"));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        accepts_before,
        "a host in backoff must not be contacted"
    );
}

#[tokio::test]
async fn backoff_expires_success_clears_it_and_removed_hosts_are_dropped() {
    let healthy = format!("http://{}", spawn_healthy_server().await);
    // Reserve a port and close it so connecting fails fast (refused).
    let refused_addr = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap()
    };
    let refused = format!("http://{refused_addr}");
    let refused_id = http_host_identifier(&refused);
    let client = NetworkClient::with_timeouts(short_timeouts());
    let semaphore = Arc::new(Semaphore::new(8));

    let hosts = vec![refused.clone()];
    for _ in 0..2 {
        let data = client.fetch_remote_metrics(&hosts, &semaphore).await;
        let status = status_for(&data.connection_statuses, &refused);
        assert_eq!(
            status.connection_state.as_deref(),
            Some(refused_port_state())
        );
    }
    let entry = client.backoff_entry(&refused_id).expect("backoff entry");
    assert_eq!(entry.consecutive_failures, 2);
    let data = client.fetch_remote_metrics(&hosts, &semaphore).await;
    assert_eq!(
        status_for(&data.connection_statuses, &refused)
            .connection_state
            .as_deref(),
        Some("backing-off")
    );

    // Once the window has passed the host is contacted again.
    client.expire_backoff_for_tests();
    let data = client.fetch_remote_metrics(&hosts, &semaphore).await;
    let status = status_for(&data.connection_statuses, &refused);
    assert_eq!(
        status.connection_state.as_deref(),
        Some(refused_port_state())
    );
    assert_eq!(status.consecutive_failures, 3);

    // Removing the host from the configuration drops its history.
    let data = client
        .fetch_remote_metrics(std::slice::from_ref(&healthy), &semaphore)
        .await;
    assert_eq!(data.connection_statuses.len(), 1);
    assert!(client.backoff_entry(&refused_id).is_none());

    // A success clears the history of a host that had failed before.
    let healthy_id = http_host_identifier(&healthy);
    client.record_failure_for_tests(&healthy_id);
    assert!(client.backoff_entry(&healthy_id).is_some());
    let data = client
        .fetch_remote_metrics(std::slice::from_ref(&healthy), &semaphore)
        .await;
    assert!(status_for(&data.connection_statuses, &healthy).is_connected);
    assert!(client.backoff_entry(&healthy_id).is_none());
}

#[tokio::test]
async fn host_pending_at_the_deadline_reports_timeout() {
    // Request timeout longer than the budget, so the deadline ends the tick.
    let (hung_addr, _) = spawn_hung_server().await;
    let hung = format!("http://{hung_addr}");
    let client = NetworkClient::with_timeouts(ScrapeTimeouts {
        connect: Duration::from_millis(200),
        request: Duration::from_secs(5),
        budget: Duration::from_millis(300),
    });
    let semaphore = Arc::new(Semaphore::new(8));
    let started = Instant::now();
    let data = client
        .fetch_remote_metrics(std::slice::from_ref(&hung), &semaphore)
        .await;
    assert!(started.elapsed() < Duration::from_secs(3));
    let status = status_for(&data.connection_statuses, &hung);
    assert!(!status.is_connected);
    assert_eq!(status.connection_state.as_deref(), Some("timeout"));
    assert!(
        status
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("within 300 ms")),
        "{status:?}"
    );
}

/// Time bounds that never decide a test's outcome, even on a loaded machine.
fn long_timeouts() -> ScrapeTimeouts {
    ScrapeTimeouts {
        connect: Duration::from_secs(10),
        request: Duration::from_secs(15),
        budget: Duration::from_secs(20),
    }
}

/// Issue #576: a monitored host must not send the viewer to another address.
#[tokio::test]
async fn redirect_is_not_followed() {
    let (target, accepts) = spawn_hung_server().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let location = format!("http://{target}/metrics");
    let router = Router::new().route(
        "/metrics",
        get(move || async move {
            (
                axum::http::StatusCode::FOUND,
                [(axum::http::header::LOCATION, location)],
            )
        }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let host = format!("http://{addr}");
    let client = NetworkClient::with_timeouts(ScrapeTimeouts {
        request: Duration::from_secs(5),
        ..long_timeouts()
    });
    let data = client
        .fetch_remote_metrics(std::slice::from_ref(&host), &Arc::new(Semaphore::new(8)))
        .await;

    assert_eq!(
        accepts.load(Ordering::SeqCst),
        0,
        "the target was contacted"
    );
    let status = status_for(&data.connection_statuses, &host);
    let error = status.last_error.as_deref().unwrap_or_default();
    assert!(error.starts_with("HTTP 302"), "{status:?}");
    assert!(error.contains("redirects are not followed"), "{status:?}");
}

/// Issue #576: a host that never got a connection slot has not failed, and is
/// the first to get one on the next tick.
#[tokio::test]
async fn queued_host_is_not_backed_off() {
    let (hung_addr, _) = spawn_hung_server().await;
    let hung = format!("http://{hung_addr}");
    let healthy = format!("http://{}", spawn_healthy_server().await);
    let hosts = [hung.clone(), healthy.clone()];
    let client = NetworkClient::with_timeouts(ScrapeTimeouts {
        connect: Duration::from_secs(1),
        budget: Duration::from_secs(3),
        ..long_timeouts()
    });
    let semaphore = Arc::new(Semaphore::new(1));
    // The first host starts at once and holds the only permit to the end.
    let data = client.fetch_remote_metrics(&hosts, &semaphore).await;

    let status = status_for(&data.connection_statuses, &healthy);
    assert_eq!(status.connection_state.as_deref(), Some("timeout"));
    assert!(
        status
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("not attempted") && e.contains("queued")),
        "{status:?}"
    );
    let healthy_id = http_host_identifier(&healthy);
    assert!(client.backoff_entry(&healthy_id).is_none());
    let entry = client.backoff_entry(&http_host_identifier(&hung));
    assert_eq!(entry.map(|e| e.consecutive_failures), Some(1));

    let data = client.fetch_remote_metrics(&hosts, &semaphore).await;
    assert!(status_for(&data.connection_statuses, &healthy).is_connected);
    // The statuses keep the configured order.
    let order: Vec<_> = data
        .connection_statuses
        .iter()
        .map(|s| s.url.clone())
        .collect();
    assert_eq!(order, hosts);
}

/// A host that got its slot with less than the connect timeout left could not
/// have answered.
#[tokio::test]
async fn host_started_just_before_the_deadline_is_not_backed_off() {
    let (hung_addr, _) = spawn_hung_server().await;
    let hung = format!("http://{hung_addr}");
    let client = NetworkClient::with_timeouts(ScrapeTimeouts {
        budget: Duration::from_millis(500),
        ..long_timeouts()
    });
    let data = client
        .fetch_remote_metrics(std::slice::from_ref(&hung), &Arc::new(Semaphore::new(1)))
        .await;
    let status = status_for(&data.connection_statuses, &hung);
    assert_eq!(status.connection_state.as_deref(), Some("timeout"));
    assert!(
        status
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("queued")),
        "{status:?}"
    );
    assert!(client.backoff_entry(&http_host_identifier(&hung)).is_none());
}

/// Issue #576: a proxy also gets the requests to loopback.
#[test]
fn a_proxy_that_reads_the_token_to_loopback_is_reported() {
    use hyper_util::client::proxy::matcher::Matcher;

    let hosts = ["127.0.0.1:1", "localhost:2", "[::1]:3", "https://localhost"].map(str::to_string);
    let notice = |token: Option<&str>, http: &str, all: &str, no: &str| {
        let client = NetworkClient::with_options(ClientOptions {
            auth_token: token.map(str::to_string),
            proxy: Some(Matcher::builder().http(http).all(all).no(no).build()),
            ..ClientOptions::default()
        });
        client.startup_notices(&hosts).pop()
    };
    let (token, proxy) = (Some("test-token"), "http://user:pw@proxy:3128");
    for (http, all) in [(proxy, ""), ("", proxy)] {
        let notice = notice(token, http, all, "").unwrap();
        assert!(notice.contains("3 of 4 hosts"), "{notice}");
        for secret in ["test-token", "user", "pw", "proxy:3128"] {
            assert!(!notice.contains(secret), "{notice}");
        }
    }
    let partly = notice(token, proxy, "", "localhost").unwrap();
    assert!(partly.contains("2 of 4 hosts"), "{partly}");
    assert_eq!(notice(token, proxy, "", "localhost,127.0.0.0/8,::1"), None);
    assert_eq!(
        notice(token, proxy, "", "*").map(|n| n.contains("2 of")),
        Some(true)
    );
    assert_eq!(notice(token, "", "", ""), None);
    assert_eq!(notice(None, proxy, "", ""), None);
}

#[test]
fn local_addresses_are_noted_once_at_startup() {
    let notices = |host: &str| {
        NetworkClient::with_options(ClientOptions {
            note_local_addresses: true,
            ..ClientOptions::default()
        })
        .startup_notices(&[host.to_string(), host.to_string()])
        .len()
    };
    for host in ["localhost:1", "10.0.0.1:1", "169.254.1.1:1", "[::1]:1"] {
        assert_eq!(notices(host), 1, "{host}");
    }
    assert_eq!(notices("192.0.2.1:1"), 0);
    assert_eq!(notices("example.com:1"), 0);
}

fn client_with_token(allow_insecure_auth: bool, timeouts: ScrapeTimeouts) -> NetworkClient {
    NetworkClient::with_options(ClientOptions {
        auth_token: Some("test-token".to_string()),
        allow_insecure_auth,
        timeouts,
        ..ClientOptions::default()
    })
}

/// A documentation-only address that is never routed.
const CLEARTEXT_HOST: &str = "192.0.2.1:9090";

#[tokio::test]
async fn cleartext_host_with_token_is_refused_without_a_request() {
    let hosts = [CLEARTEXT_HOST.to_string()];
    let client = client_with_token(false, long_timeouts());
    let semaphore = Arc::new(Semaphore::new(8));

    let started = Instant::now();
    // More ticks than it takes to back off from a failing host.
    for _ in 0..3 {
        let data = client.fetch_remote_metrics(&hosts, &semaphore).await;
        let status = status_for(&data.connection_statuses, CLEARTEXT_HOST);
        assert!(!status.is_connected);
        assert_eq!(status.connection_state.as_deref(), Some("insecure-auth"));
        let error = status.last_error.as_deref().unwrap_or_default();
        assert!(error.starts_with("insecure-auth"), "{status:?}");
        assert!(error.contains("ALL_SMI_ALLOW_INSECURE_AUTH"), "{status:?}");
    }
    assert!(started.elapsed() < long_timeouts().connect / 2);
    assert!(client.backoff_entry(CLEARTEXT_HOST).is_none());

    assert_eq!(client.refused_hosts(&hosts), 1);
    let notice = client.token_notice(&hosts).unwrap();
    assert!(notice.contains("1 of 1 hosts will not be"), "{notice}");
    assert!(!notice.contains("test-token"), "{notice}");
}

#[tokio::test]
async fn cleartext_host_is_attempted_with_the_opt_out() {
    let hosts = [CLEARTEXT_HOST.to_string(), "https://192.0.2.1".to_string()];
    let client = client_with_token(true, short_timeouts());
    let data = client
        .fetch_remote_metrics(&hosts[..1], &Arc::new(Semaphore::new(8)))
        .await;

    let status = status_for(&data.connection_statuses, CLEARTEXT_HOST);
    assert_ne!(status.connection_state.as_deref(), Some("insecure-auth"));
    assert!(client.backoff_entry(CLEARTEXT_HOST).is_some());

    assert_eq!(client.refused_hosts(&hosts), 0);
    let notice = client.token_notice(&hosts).unwrap();
    assert!(
        notice.contains("cleartext HTTP to 1 of 2 hosts"),
        "{notice}"
    );
}

#[tokio::test]
async fn loopback_host_still_receives_the_token() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let recorded = seen.clone();
    let router = Router::new().route(
        "/metrics",
        get(move |headers: axum::http::HeaderMap| async move {
            let values = headers.get_all(axum::http::header::AUTHORIZATION);
            recorded.lock().unwrap().extend(values.iter().cloned());
            METRICS
        }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let client = client_with_token(false, long_timeouts());
    let hosts = std::slice::from_ref(&host);
    let data = client
        .fetch_remote_metrics(hosts, &Arc::new(Semaphore::new(8)))
        .await;

    assert!(status_for(&data.connection_statuses, &host).is_connected);
    let seen = seen.lock().unwrap();
    assert_eq!(*seen, ["Bearer test-token"]);
    assert_eq!(client.token_notice(hosts), None);
}

/// The TUI has no log, so a host that is backing off keeps showing why.
#[tokio::test]
async fn backing_off_status_names_the_last_error() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let router = Router::new().route(
        "/metrics",
        get(|| async { axum::http::StatusCode::UNAUTHORIZED }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let client = NetworkClient::with_timeouts(long_timeouts());
    let hosts = std::slice::from_ref(&host);
    let semaphore = Arc::new(Semaphore::new(8));
    client.fetch_remote_metrics(hosts, &semaphore).await;
    // Failures on record put the next attempt well into the future.
    for _ in 0..6 {
        client.record_failure_for_tests(&host);
    }

    let data = client.fetch_remote_metrics(hosts, &semaphore).await;
    let status = status_for(&data.connection_statuses, &host);
    assert_eq!(status.connection_state.as_deref(), Some("backing-off"));
    let error = status.last_error.as_deref().unwrap_or_default();
    assert!(error.contains("last error: HTTP 401"), "{status:?}");
}
