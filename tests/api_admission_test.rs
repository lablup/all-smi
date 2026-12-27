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

//! The bearer token and the `Host` allowlist on the router that
//! `run_api_mode` serves (issue #563).

#![cfg(feature = "cli")]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use all_smi::api::admission::Admission;
use all_smi::api::collection_health::CollectionHealth;
use all_smi::api::server_state::ApiState;
use all_smi::api::{FrameBus, build_router};
use all_smi::app_state::AppState;
use all_smi::device::process_list::ProcessPolicy;
use all_smi::snapshot::Snapshot;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::RwLock;

const TOKEN: &str = "example-token";
const DATA_PATHS: [&str; 3] = ["/metrics", "/snapshot", "/events"];

/// Serve the router with the given checks and one published frame.
async fn serve(token: Option<&str>, allowed_hosts: Option<&str>) -> SocketAddr {
    let interval = Duration::from_secs(30);
    let bus = FrameBus::new(interval, ProcessPolicy::default());
    bus.publish(Snapshot {
        schema: 1,
        timestamp: "2026-04-20T00:00:00Z".to_string(),
        hostname: "test-host".to_string(),
        gpus: Some(Vec::new()),
        cpus: Some(Vec::new()),
        memory: Some(Vec::new()),
        chassis: Some(Vec::new()),
        processes: None,
        storage: None,
        errors: Vec::new(),
    })
    .await;
    let state = ApiState::new(
        Arc::new(RwLock::new(AppState::default())),
        bus,
        Arc::new(CollectionHealth::new(interval, interval, false)),
    );
    let admission = Admission::new(token, allowed_hosts).unwrap_or_else(|e| panic!("{e}"));
    let router = build_router(state, &admission);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await });
    address
}

/// Send `head` as it is and return the response in lowercase. The body is
/// included when its length is known: `/events` never ends.
async fn exchange(address: SocketAddr, head: &str) -> String {
    let exchange = async {
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream.write_all(head.as_bytes()).await.unwrap();
        let mut received = Vec::new();
        while !received.windows(4).any(|w| w == b"\r\n\r\n") {
            let mut chunk = [0u8; 4096];
            let read = stream.read(&mut chunk).await.unwrap();
            assert!(read > 0, "closed before the response head was complete");
            received.extend_from_slice(&chunk[..read]);
        }
        let end = received.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let head = String::from_utf8_lossy(&received[..end]).to_ascii_lowercase();
        let length = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .map_or(0, |length| length.parse::<usize>().unwrap());
        let missing = (end + length).saturating_sub(received.len());
        let mut rest = vec![0u8; missing];
        stream.read_exact(&mut rest).await.unwrap();
        received.extend_from_slice(&rest);
        String::from_utf8_lossy(&received).to_ascii_lowercase()
    };
    tokio::time::timeout(Duration::from_secs(10), exchange)
        .await
        .unwrap_or_else(|_| panic!("no response to {head:?}"))
}

fn status(response: &str) -> u16 {
    response.split(' ').nth(1).unwrap().parse().unwrap()
}

async fn get(address: SocketAddr, path: &str, host: &str, headers: &str) -> String {
    exchange(
        address,
        &format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n{headers}\r\n"),
    )
    .await
}

#[tokio::test]
async fn data_needs_the_token_and_readiness_does_not() {
    let address = serve(Some(TOKEN), None).await;
    for path in DATA_PATHS {
        for headers in [
            "",
            "Authorization: Bearer other-token\r\n",
            "Authorization: Basic example-token\r\n",
        ] {
            let refused = get(address, path, "localhost", headers).await;
            assert_eq!(status(&refused), 401, "{path} {headers}");
            assert!(
                refused.contains("\r\nwww-authenticate: bearer\r\n"),
                "{refused}"
            );
            assert!(
                refused.contains("\r\ncache-control: no-store\r\n"),
                "{refused}"
            );
            assert!(refused.contains("bearer token is required"), "{refused}");
            assert!(!refused.contains(TOKEN), "{refused}");
            assert!(!refused.contains("other-token"), "{refused}");
        }
        for scheme in ["Bearer", "bearer"] {
            let headers = format!("Authorization: {scheme} {TOKEN}\r\n");
            let accepted = get(address, path, "localhost", &headers).await;
            assert_eq!(status(&accepted), 200, "{path} {scheme}");
        }
    }
    // 503 is the honest answer: no collection cycle has completed here.
    assert_eq!(
        status(&get(address, "/-/ready", "localhost", "").await),
        503
    );
}

/// The browser sends no credentials with a preflight request, so requiring
/// them there would lock out every permitted origin.
#[tokio::test]
async fn a_preflight_request_may_ask_for_the_authorization_header() {
    let request = "OPTIONS /metrics HTTP/1.1\r\nHost: localhost\r\nOrigin: http://app.example\r\n\
                   Access-Control-Request-Method: GET\r\n\
                   Access-Control-Request-Headers: authorization\r\n\r\n";
    let allows = |response: &str| {
        assert_eq!(status(response), 200, "{response}");
        response
            .lines()
            .find(|line| line.starts_with("access-control-allow-headers:"))
            .unwrap()
            .contains("authorization")
    };
    let with_token = serve(Some(TOKEN), None).await;
    assert!(allows(&exchange(with_token, request).await));
    let without_token = serve(None, None).await;
    assert!(!allows(&exchange(without_token, request).await));
}

#[tokio::test]
async fn without_settings_every_request_is_served() {
    let address = serve(None, None).await;
    for path in DATA_PATHS {
        for host in ["localhost", "rebound.example:9090", "[::1]"] {
            assert_eq!(status(&get(address, path, host, "").await), 200);
        }
    }
    let no_host = exchange(address, "GET /metrics HTTP/1.0\r\n\r\n").await;
    assert_eq!(status(&no_host), 200);
}

#[tokio::test]
async fn data_is_served_for_listed_hosts_only() {
    let address = serve(None, Some("node-1.example, 127.0.0.1:9090, [::1]")).await;
    for path in DATA_PATHS {
        for host in ["node-1.example:9090", "NODE-1.EXAMPLE", "[::1]:9090"] {
            assert_eq!(status(&get(address, path, host, "").await), 200, "{host}");
        }
        for host in ["rebound.example:9090", "127.0.0.1:9091", ""] {
            let refused = get(address, path, host, "").await;
            assert_eq!(status(&refused), 421, "{path} {host}");
            assert!(!refused.contains("rebound"), "{refused}");
        }
    }
    // Probes send the address of the pod or host.
    let ready = get(address, "/-/ready", "192.0.2.7:9090", "").await;
    assert_eq!(status(&ready), 503);
}

#[tokio::test]
async fn unusual_ways_to_name_the_host_are_covered() {
    let address = serve(None, Some("node-1.example")).await;
    for (head, expected) in [
        // HTTP/1.0 may leave the header out. Then nothing shows that the
        // request was meant for this server.
        ("GET /metrics HTTP/1.0\r\n\r\n", 421),
        ("GET /metrics HTTP/1.0\r\nHost: node-1.example\r\n\r\n", 200),
        // With a full URL as the target, that host counts.
        (
            "GET http://node-1.example:9090/metrics HTTP/1.1\r\nHost: other.example\r\n\r\n",
            200,
        ),
        (
            "GET http://other.example/metrics HTTP/1.1\r\nHost: node-1.example\r\n\r\n",
            421,
        ),
        (
            "GET /metrics HTTP/1.1\r\nHost: node-1.example\r\nHost: other.example\r\n\r\n",
            421,
        ),
    ] {
        assert_eq!(status(&exchange(address, head).await), expected, "{head}");
    }
}

#[tokio::test]
async fn both_checks_apply_together() {
    let address = serve(Some(TOKEN), Some("node-1.example")).await;
    let token = format!("Authorization: Bearer {TOKEN}\r\n");
    for (host, headers, expected) in [
        ("node-1.example", token.as_str(), 200),
        ("node-1.example", "", 401),
        ("other.example", token.as_str(), 421),
        ("other.example", "", 421),
    ] {
        let response = get(address, "/metrics", host, headers).await;
        assert_eq!(status(&response), expected, "{host} {headers}");
    }
}
