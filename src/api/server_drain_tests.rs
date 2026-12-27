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

//! Shutdown with requests still open (issue #555): an endless `/events`
//! stream must not keep the final energy WAL flush from running, and a
//! request that ends in time must still get its response.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{Router, routing::get};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::RwLock;
use tokio::sync::mpsc;

use super::*;
use crate::api::latch::Latch;
#[cfg(unix)]
use crate::api::listen::serve_both;
use crate::api::listen::serve_one;
use crate::api::shutdown::DRAIN_LIMIT;
use crate::device::process_list::ProcessPolicy;
use crate::metrics::energy::{EnergyKey, PowerIntegrator};
use crate::metrics::energy_wal::{replay_from_path, spawn_wal_flush_task};

/// Only a hang reaches this.
const PATIENCE: Duration = Duration::from_secs(30);

/// The limits of a server without any setting.
fn limits() -> ConnLimits {
    ConnLimits::from_env()
}

/// `/events` as served in production, and `/slow`, which needs a third of
/// the drain limit. Every `/slow` request reports its start.
fn app() -> (Router, SharedState, mpsc::UnboundedReceiver<()>) {
    let state: SharedState = Arc::new(RwLock::new(AppState::new()));
    let (started, starts) = mpsc::unbounded_channel();
    let slow = move || {
        let started = started.clone();
        async move {
            started.send(()).unwrap();
            tokio::time::sleep(DRAIN_LIMIT / 3).await;
            "slow response"
        }
    };
    let second = Duration::from_secs(1);
    let state_of_router = ApiState::new(
        state.clone(),
        FrameBus::new(second, ProcessPolicy::default()),
        Arc::new(CollectionHealth::new(second, second, false)),
    );
    let router = build_router(state_of_router, &Admission::open()).route("/slow", get(slow));
    (router, state, starts)
}

async fn request<S: AsyncWrite + Unpin>(stream: &mut S, path: &str) {
    let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
}

/// Open `/events` and wait for the response to start.
async fn open_events<S: AsyncRead + AsyncWrite + Unpin>(mut stream: S) -> S {
    request(&mut stream, "/events").await;
    let mut head = [0u8; 15];
    stream.read_exact(&mut head).await.unwrap();
    assert_eq!(&head, b"HTTP/1.1 200 OK");
    stream
}

/// Raise `stop` while `/events` and `/slow` are open on `streams`, and check
/// that the slow request is answered and the server returns in time.
async fn shut_down_with_open_requests<S>(
    events: S,
    mut slow: S,
    mut starts: mpsc::UnboundedReceiver<()>,
    stop: &Latch,
    server: tokio::task::JoinHandle<()>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let _events = open_events(events).await;
    request(&mut slow, "/slow").await;
    starts.recv().await.unwrap();

    let requested = Instant::now();
    stop.trigger();
    let mut response = String::new();
    slow.read_to_string(&mut response).await.unwrap();
    assert!(response.ends_with("slow response"), "{response}");
    server.await.unwrap();
    let took = requested.elapsed();
    assert!(took >= DRAIN_LIMIT, "the stream was open, took {took:?}");
}

#[tokio::test]
async fn an_open_event_stream_does_not_keep_the_wal_from_being_flushed() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let wal_path = dir.path().join("energy-wal.bin");
    let (app, state, starts) = app();
    let key = EnergyKey::gpu("test-host", "uuid-drain");
    {
        let mut state = state.write().await;
        let integrator = state.energy.integrator_mut();
        let start = Instant::now();
        integrator.record_sample(key.clone(), start, 100.0);
        integrator.record_sample(key.clone(), start + Duration::from_secs(10), 100.0);
    }
    let wal = spawn_wal_flush_task(state, wal_path.clone(), Duration::from_secs(3600));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Latch::new();
    let shutdown = stop.clone();
    let server = tokio::spawn(async move {
        serve_one("TCP", listener, app, limits(), shutdown.wait()).await;
    });
    let events = TcpStream::connect(addr).await.unwrap();
    let slow = TcpStream::connect(addr).await.unwrap();
    tokio::time::timeout(PATIENCE, async {
        shut_down_with_open_requests(events, slow, starts, &stop, server).await;
        // What `run_api_mode` does once the listeners return.
        wal.shutdown().await;
    })
    .await
    .expect("shutdown completes");

    let index = replay_from_path(&wal_path, &mut PowerIntegrator::default()).unwrap();
    assert_eq!(
        index.lookup(key.host_hash(), key.device_hash()),
        Some(1_000.0)
    );
}

#[tokio::test]
async fn a_server_without_open_requests_does_not_wait_for_the_limit() {
    let (app, _state, _starts) = app();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stop = Latch::new();
    stop.trigger();
    let requested = Instant::now();
    serve_one("TCP", listener, app, limits(), stop.wait()).await;
    assert!(requested.elapsed() < DRAIN_LIMIT);
}

#[cfg(unix)]
#[tokio::test]
async fn an_open_event_stream_does_not_block_the_unix_socket_or_both_listeners() {
    use tokio::net::{UnixListener, UnixStream};

    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let socket_only = async {
        let path = dir.path().join("one.sock");
        let (app, _state, starts) = app();
        let listener = UnixListener::bind(&path).unwrap();
        let stop = Latch::new();
        let shutdown = stop.clone();
        let server = tokio::spawn(async move {
            serve_one("Unix socket", listener, app, limits(), shutdown.wait()).await;
        });
        let events = UnixStream::connect(&path).await.unwrap();
        let slow = UnixStream::connect(&path).await.unwrap();
        shut_down_with_open_requests(events, slow, starts, &stop, server).await;
    };
    // The idle TCP listener is done at once. That must not cut off the
    // requests on the socket.
    let both = async {
        let path = dir.path().join("two.sock");
        let (app, _state, starts) = app();
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let unix = UnixListener::bind(&path).unwrap();
        let stop = Latch::new();
        let shutdown = stop.clone();
        let server = tokio::spawn(async move {
            serve_both((tcp, app.clone()), (unix, app), limits(), shutdown.wait()).await;
        });
        let events = UnixStream::connect(&path).await.unwrap();
        let slow = UnixStream::connect(&path).await.unwrap();
        shut_down_with_open_requests(events, slow, starts, &stop, server).await;
    };
    tokio::time::timeout(PATIENCE, async { tokio::join!(socket_only, both) })
        .await
        .expect("shutdown completes");
}
