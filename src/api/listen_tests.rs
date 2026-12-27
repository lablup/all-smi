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

//! Binding, the connection limits, and serving one listener when the other
//! one fails (issue #563).

use std::time::Instant;

use axum::response::sse::{Event, Sse};
use axum::routing::get;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;

use super::*;

/// Only a hang reaches this.
const PATIENCE: Duration = Duration::from_secs(20);

const HEADER_TIMEOUT: Duration = Duration::from_millis(200);

/// How long an answer that must not come is waited for.
const SILENCE: Duration = Duration::from_millis(300);

fn limits(max_connections: usize, header_read_timeout: Duration) -> ConnLimits {
    ConnLimits {
        max_connections,
        header_read_timeout,
    }
}

/// `/` answers at once. `/stream` sends an event every 50 ms without end.
fn app() -> Router {
    let events = || async {
        Sse::new(futures_util::stream::unfold((), |()| async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            Some((
                Ok::<_, std::convert::Infallible>(Event::default().data("tick")),
                (),
            ))
        }))
    };
    Router::new()
        .route("/", get(|| async { "hello" }))
        .route("/stream", get(events))
}

/// Serve [`app`] on a loopback port until the latch is raised.
async fn start(limits: ConnLimits) -> (SocketAddr, Latch, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let stop = Latch::new();
    let shutdown = stop.clone();
    let server = tokio::spawn(async move {
        serve_one("TCP", listener, app(), limits, shutdown.wait()).await;
    });
    (address, stop, server)
}

async fn request(address: SocketAddr, path: &str) -> TcpStream {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    stream
}

async fn assert_answered(stream: &mut TcpStream) {
    let mut status = [0u8; 15];
    tokio::time::timeout(PATIENCE, stream.read_exact(&mut status))
        .await
        .expect("no answer")
        .unwrap();
    assert_eq!(&status, b"HTTP/1.1 200 OK");
}

/// Wait until the server closes `stream`, and return what it sent.
async fn read_to_end(mut stream: TcpStream) -> String {
    let mut received = String::new();
    tokio::time::timeout(PATIENCE, stream.read_to_string(&mut received))
        .await
        .expect("the server never closed the connection")
        .unwrap();
    received
}

#[tokio::test]
async fn a_client_that_sends_no_request_head_is_disconnected() {
    let (address, _stop, server) = start(limits(0, HEADER_TIMEOUT)).await;
    let connected = Instant::now();
    let silent = TcpStream::connect(address).await.unwrap();
    let mut partial = TcpStream::connect(address).await.unwrap();
    partial.write_all(b"GET / HTTP/1.1\r\nHo").await.unwrap();
    // Idle after an answered request.
    let idle = request(address, "/").await;

    let (from_silent, from_partial, from_idle) =
        tokio::join!(read_to_end(silent), read_to_end(partial), read_to_end(idle));
    assert!(connected.elapsed() >= HEADER_TIMEOUT);
    assert!(!from_silent.contains("200 OK"));
    assert!(!from_partial.contains("200 OK"));
    assert!(from_idle.ends_with("hello"), "{from_idle}");
    server.abort();
}

#[tokio::test]
async fn a_stream_outlives_the_header_timeout_and_ends_on_shutdown() {
    let (address, stop, server) = start(limits(0, HEADER_TIMEOUT)).await;
    let mut stream = request(address, "/stream").await;
    assert_answered(&mut stream).await;
    let opened = Instant::now();
    let mut buffer = [0u8; 1024];
    while opened.elapsed() < HEADER_TIMEOUT * 3 {
        let read = tokio::time::timeout(PATIENCE, stream.read(&mut buffer))
            .await
            .unwrap()
            .unwrap();
        assert!(read > 0, "the stream was closed");
    }
    stop.trigger();
    tokio::time::timeout(PATIENCE, server)
        .await
        .expect("an open stream kept the server from stopping")
        .unwrap();
}

#[tokio::test]
async fn a_client_over_the_limit_waits_for_a_connection_to_close() {
    let (address, _stop, server) = start(limits(2, PATIENCE * 2)).await;
    let mut held = Vec::new();
    for _ in 0..2 {
        let mut stream = request(address, "/").await;
        assert_answered(&mut stream).await;
        held.push(stream);
    }
    let mut third = request(address, "/").await;
    let mut byte = [0u8; 1];
    tokio::time::timeout(SILENCE, third.peek(&mut byte))
        .await
        .expect_err("the third connection was served over the limit");
    drop(held.pop());
    assert_answered(&mut third).await;
    server.abort();
}

/// Clients that stay silent delay others for one header timeout at most.
#[tokio::test]
async fn silent_clients_do_not_block_the_server_for_good() {
    let (address, _stop, server) = start(limits(3, HEADER_TIMEOUT)).await;
    let mut silent = Vec::new();
    for _ in 0..8 {
        silent.push(TcpStream::connect(address).await.unwrap());
    }
    assert_answered(&mut request(address, "/").await).await;
    server.abort();
}

#[test]
fn an_empty_limit_means_the_default() {
    for value in ["", " "] {
        assert_eq!(parse_limit(value, 256), Ok(256));
    }
    assert_eq!(parse_limit(" 12 ", 256), Ok(12));
    assert_eq!(parse_limit("0", 256), Ok(0));
    assert!(parse_limit("many", 256).is_err());
}

#[test]
fn every_listener_gets_a_permit_and_zero_means_no_limit() {
    let available = |max, listeners| {
        limits(max, HEADER_TIMEOUT)
            .permits(listeners)
            .map(|permits| permits.available_permits())
    };
    assert_eq!(available(0, 2), None);
    assert_eq!(available(1, 1), Some(1));
    assert_eq!(available(1, 2), Some(2));
    assert_eq!(available(512, 2), Some(512));
    assert_eq!(available(usize::MAX, 1), Some(Semaphore::MAX_PERMITS));
}

/// Both listeners take permits from one pool. With a pool of two and a quiet
/// Unix socket, TCP still has one connection at a time.
#[cfg(unix)]
#[tokio::test]
async fn a_quiet_listener_does_not_block_the_other_at_the_smallest_limit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("quiet.sock");
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let unix = UnixListener::bind(&path).unwrap();
    let address = tcp.local_addr().unwrap();
    let server = tokio::spawn(serve_both(
        (tcp, app()),
        (unix, app()),
        limits(1, PATIENCE * 2),
        std::future::pending(),
    ));
    let mut first = request(address, "/").await;
    assert_answered(&mut first).await;
    let mut second = request(address, "/").await;
    let mut byte = [0u8; 1];
    tokio::time::timeout(SILENCE, second.peek(&mut byte))
        .await
        .expect_err("served over the limit");
    drop(first);
    assert_answered(&mut second).await;
    server.abort();
}

fn endpoints(tcp: Option<SocketAddr>) -> Endpoints {
    Endpoints {
        tcp,
        #[cfg(unix)]
        socket: None,
    }
}

#[tokio::test]
async fn the_tcp_listener_is_on_the_requested_address() {
    for address in ["127.0.0.1", "0.0.0.0", "::1"] {
        let address: IpAddr = address.parse().unwrap();
        if address.is_ipv6() && std::net::TcpListener::bind((address, 0)).is_err() {
            eprintln!("no IPv6 loopback here, skipping {address}");
            continue;
        }
        let bound = bind(endpoints(Some(SocketAddr::new(address, 0))))
            .await
            .expect("binds");
        let actual = bound.tcp.unwrap().local_addr().unwrap();
        assert_eq!(actual.ip(), address);
        assert_ne!(actual.port(), 0);
    }
}

#[tokio::test]
async fn without_any_listener_there_is_nothing_to_serve() {
    assert!(bind(endpoints(None)).await.is_none());

    let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = taken.local_addr().unwrap();
    assert!(bind(endpoints(Some(address))).await.is_none());
}

/// A problem with the socket path must not take the metrics off the network,
/// and the file in the way stays.
#[cfg(unix)]
#[tokio::test]
async fn a_failing_unix_bind_leaves_the_tcp_listener_serving() {
    let dir = tempfile::tempdir().unwrap();
    let in_the_way = dir.path().join("all-smi.sock");
    std::fs::write(&in_the_way, "contents").unwrap();
    let bound = bind(Endpoints {
        tcp: Some("127.0.0.1:0".parse().unwrap()),
        socket: Some(in_the_way.to_str().unwrap().to_string()),
    })
    .await
    .expect("TCP is left");
    assert!(bound.unix.is_none());
    let address = bound.tcp.as_ref().unwrap().local_addr().unwrap();
    let server = tokio::spawn(bound.serve(
        app(),
        Router::new(),
        limits(0, PATIENCE),
        std::future::pending(),
    ));
    assert_answered(&mut request(address, "/").await).await;
    assert_eq!(std::fs::read(&in_the_way).unwrap(), b"contents");
    server.abort();

    // With no TCP listener either, nothing is left.
    let only_unix = Endpoints {
        tcp: None,
        socket: Some(in_the_way.to_str().unwrap().to_string()),
    };
    assert!(bind(only_unix).await.is_none());
}

#[test]
fn exposure_is_warned_about_where_it_is_not_intended() {
    let warning = |address: &str, token| exposure_warning(address.parse().unwrap(), token);
    for address in ["0.0.0.0", "::", "::ffff:0.0.0.0"] {
        assert!(warning(address, false).unwrap().contains("--bind"));
        assert!(warning(address, true).unwrap().contains("unencrypted"));
    }
    // The operator chose this address.
    assert_eq!(warning("192.0.2.1", false), None);
    assert!(warning("192.0.2.1", true).unwrap().contains("unencrypted"));
    for address in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
        assert_eq!(warning(address, false), None);
        assert_eq!(warning(address, true), None);
    }
}
