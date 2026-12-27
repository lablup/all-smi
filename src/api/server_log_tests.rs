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

//! What a client can add to the log of the real router at the default level
//! (issue #578).

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::RwLock;
use tracing_subscriber::layer::SubscriberExt;

use super::*;
use crate::api::handlers::events::DEFAULT_MAX_SSE_SUBSCRIBERS;
use crate::device::process_list::ProcessPolicy;

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Status line of the answer to `GET path`.
async fn status(address: std::net::SocketAddr, path: &str) -> String {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.unwrap();
    answer.lines().next().unwrap_or_default().to_string()
}

/// The runtime has one thread, so the server logs to this test's subscriber.
#[tokio::test]
async fn refused_requests_do_not_fill_the_log() {
    let second = Duration::from_secs(1);
    let bus = FrameBus::new(second, ProcessPolicy::default());
    let held: Vec<_> = (0..DEFAULT_MAX_SSE_SUBSCRIBERS)
        .map(|_| bus.try_sse_slot().unwrap())
        .collect();
    let state = ApiState::new(
        Arc::new(RwLock::new(AppState::new())),
        bus,
        Arc::new(CollectionHealth::new(second, second, false)),
    );
    let router = build_router(state, &Admission::open());

    // Only now, because building the router logs the CORS allowlist, which
    // another test may have set at this moment.
    let captured = Captured::default();
    let writer = captured.clone();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::registry()
            .with(tracing_subscriber::EnvFilter::new(
                crate::api::DEFAULT_LOG_FILTER,
            ))
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(move || writer.clone()),
            ),
    );
    tracing::info!("capturing");

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await });

    for _ in 0..5 {
        for path in ["/events", "/-/ready"] {
            let line = status(address, path).await;
            assert!(line.contains("503"), "{path}: {line}");
        }
    }
    server.abort();
    drop(held);

    let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    let lines: Vec<&str> = log.lines().collect();
    assert!(lines[0].contains("capturing"), "{log}");
    assert!(!log.contains("tower_http"), "{log}");
    // The limit is shared by the process, so another test may have used it.
    assert!(lines.len() <= 2, "{log}");
    assert!(lines[1..].iter().all(|line| line.contains("SSE")), "{log}");
}
