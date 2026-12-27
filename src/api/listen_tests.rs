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
        write_stall_timeout: PATIENCE * 2,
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
fn a_semaphore_stays_within_its_maximum_and_zero_means_no_limit() {
    assert!(semaphore(0).is_none());
    assert_eq!(semaphore(3).unwrap().available_permits(), 3);
    assert_eq!(
        semaphore(usize::MAX).unwrap().available_permits(),
        Semaphore::MAX_PERMITS
    );
}

#[cfg(unix)]
#[test]
fn the_unix_socket_has_connections_of_its_own() {
    let pools = |max| {
        limits(max, HEADER_TIMEOUT)
            .pools()
            .map(|pool| pool.map(|permits| permits.available_permits()))
    };
    assert_eq!(pools(0), [None, None]);
    // Each listener needs one to accept anybody.
    assert_eq!(pools(1), [Some(1), Some(1)]);
    assert_eq!(pools(2), [Some(1), Some(1)]);
    assert_eq!(pools(5), [Some(3), Some(2)]);
    assert_eq!(pools(32), [Some(16), Some(16)]);
    assert_eq!(pools(512), [Some(496), Some(16)]);
}

#[test]
fn connections_that_do_not_fit_in_the_open_files_are_warned_about() {
    let warning = |max, soft| limits(max, HEADER_TIMEOUT).open_files_warning(soft);
    assert_eq!(warning(512, Some(1024)), None);
    assert_eq!(warning(512, Some(576)), None);
    assert_eq!(warning(512, None), None);
    let warning = warning(512, Some(256)).unwrap();
    assert!(warning.contains("512") && warning.contains("256"));
}

/// One request is answered, one waits: the smallest limit still lets a client
/// of either listener in, and a quiet or a busy one does not block the other.
#[cfg(unix)]
#[tokio::test]
async fn each_listener_serves_at_the_smallest_limit() {
    use tokio::net::{UnixListener, UnixStream};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("all-smi.sock");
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

    let mut local = UnixStream::connect(&path).await.unwrap();
    local.write_all(b"GET / HTTP/1.0\r\n\r\n").await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(PATIENCE, local.read_to_string(&mut response))
        .await
        .expect("TCP clients locked out the Unix socket")
        .unwrap();
    assert!(response.ends_with("hello"), "{response}");

    drop(first);
    assert_answered(&mut second).await;
    server.abort();
}

/// A client that never reads is cut off once the socket buffers are full. One
/// that reads the same endless response is not.
#[tokio::test]
async fn a_client_that_stops_reading_is_disconnected() {
    // Set when the server drops the response.
    let dropped = Latch::new();
    struct OnDrop(Latch);
    impl Drop for OnDrop {
        fn drop(&mut self) {
            self.0.trigger();
        }
    }
    let flood = {
        let dropped = dropped.clone();
        move |axum::extract::Path(client): axum::extract::Path<String>| {
            let guard = (client == "silent").then(|| OnDrop(dropped.clone()));
            async move {
                axum::body::Body::from_stream(futures_util::stream::unfold(guard, |guard| async {
                    tokio::task::yield_now().await;
                    let chunk = Ok::<_, std::convert::Infallible>(vec![b'x'; 32 * 1024]);
                    Some((chunk, guard))
                }))
            }
        }
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut limits = limits(0, PATIENCE * 2);
    limits.write_stall_timeout = Duration::from_millis(500);
    let app = Router::new().route("/{client}", get(flood));
    let server = tokio::spawn(async move {
        serve_one("TCP", listener, app, limits, std::future::pending()).await;
    });

    let mut reading = request(address, "/reading").await;
    let _silent = request(address, "/silent").await;
    let mut buffer = vec![0u8; 64 * 1024];
    let read_until_dropped = async {
        while !dropped.is_triggered() {
            let read = reading.read(&mut buffer).await.unwrap();
            assert!(read > 0, "the reading client was disconnected");
        }
        reading.read_exact(&mut buffer).await.unwrap();
    };
    tokio::time::timeout(PATIENCE, read_until_dropped)
        .await
        .expect("the silent client kept its connection");
    server.abort();
}

/// The file has to be gone before the socket closes. Otherwise the next server
/// can take over the path in between and lose its own file to this one.
#[cfg(unix)]
#[tokio::test]
async fn the_socket_file_is_gone_while_open_requests_drain() {
    if !crate::common::test_env::in_own_process(
        module_path!(),
        "the_socket_file_is_gone_while_open_requests_drain",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("all-smi.sock");
    let socket_only = || {
        bind(Endpoints {
            tcp: None,
            socket: Some(path.to_str().unwrap().to_string()),
        })
    };
    let bound = socket_only().await.unwrap();
    let stop = Latch::new();
    let shutdown = stop.clone();
    let server = tokio::spawn(async move {
        let limits = limits(0, PATIENCE);
        bound
            .serve(Router::new(), app(), limits, shutdown.wait())
            .await;
    });
    let mut stream = tokio::net::UnixStream::connect(&path).await.unwrap();
    stream
        .write_all(b"GET /stream HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    stream.read_u8().await.unwrap();

    stop.trigger();
    tokio::time::timeout(PATIENCE, async {
        while path.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the socket file was not removed");
    assert!(!server.is_finished(), "the stream is still open");
    let _successor = socket_only().await.expect("the path is free");
    server.await.unwrap();
    assert!(path.exists(), "the file of the next server was removed");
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
