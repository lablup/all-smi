//! HTTP server implementation for the mock server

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

use anyhow::Result;
use futures_util::future::join_all;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::{TokioIo, TokioTimer};
use rand::{RngExt, rng};
use std::collections::HashMap;
use std::convert::Infallible;
use std::fs::File;
use std::io::Write;
use std::net::SocketAddr;
use std::ops::RangeInclusive;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::time::interval;

use crate::mock::Args;
use crate::mock::constants::{
    CONNECTION_IDLE_TIMEOUT_SECS, MAX_CONNECTIONS_PER_SERVER, UPDATE_INTERVAL_SECS,
};
use crate::mock::metrics::PlatformType;
use crate::mock::node::MockNode;

/// Parse port range from string (e.g., "10001-10010" or "10001")
pub fn parse_port_range(range_str: &str) -> Result<RangeInclusive<u16>> {
    if let Some((start, end)) = range_str.split_once('-') {
        Ok(start.parse()?..=end.parse()?)
    } else {
        let port = range_str.parse()?;
        Ok(port..=port)
    }
}

/// Handle incoming HTTP request
pub async fn handle_request(
    _req: Request<hyper::body::Incoming>,
    nodes: Arc<Mutex<HashMap<u16, MockNode>>>,
    port: u16,
) -> Result<Response<String>, Infallible> {
    // Check if node is responding and copy response data
    let (is_responding, metrics) = {
        let nodes_guard = nodes.lock().unwrap();
        let node = nodes_guard.get(&port).unwrap();
        (node.is_responding, node.get_response().to_string())
    };

    // If node is not responding, simulate a connection timeout/error
    if !is_responding {
        // Return a 503 Service Unavailable to simulate failure
        let response = Response::builder()
            .status(503)
            .header("Content-Type", "text/plain; charset=utf-8")
            .body("Service temporarily unavailable".to_string())
            .unwrap();
        return Ok(response);
    }

    // Build optimized HTTP response with performance headers
    let response = Response::builder()
        .status(200)
        .header("Content-Type", "text/plain; charset=utf-8")
        .header("Cache-Control", "max-age=2, must-revalidate") // Cache for 2 seconds
        .header("Connection", "keep-alive") // Enable connection reuse
        .header("Keep-Alive", "timeout=60, max=1000") // Keep connections alive
        .header("Content-Length", metrics.len().to_string()) // Explicit content length
        .body(metrics)
        .unwrap();

    Ok(response)
}

/// Start background updater task that updates all nodes every UPDATE_INTERVAL_SECS
pub fn start_updater_task(
    nodes: Arc<Mutex<HashMap<u16, MockNode>>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = interval(Duration::from_secs(UPDATE_INTERVAL_SECS));
        loop {
            interval.tick().await;
            let mut nodes_guard = nodes.lock().unwrap();
            for node in nodes_guard.values_mut() {
                node.update();
            }
        }
    })
}

/// Start failure simulation task if failure_nodes > 0
pub fn start_failure_task(
    nodes: Arc<Mutex<HashMap<u16, MockNode>>>,
    failure_count: u32,
) -> Option<tokio::task::JoinHandle<()>> {
    if failure_count == 0 {
        return None;
    }

    Some(tokio::spawn(async move {
        let mut interval = interval(Duration::from_secs(10)); // Every 10 seconds
        loop {
            interval.tick().await;
            let mut rng = rng(); // Create RNG inside the loop to avoid Send issues
            let mut nodes_guard = nodes.lock().unwrap();
            let port_list: Vec<u16> = nodes_guard.keys().cloned().collect();

            if port_list.len() as u32 >= failure_count {
                // Randomly select nodes to fail
                let mut selected_ports = Vec::new();
                while selected_ports.len() < failure_count as usize {
                    let port = port_list[rng.random_range(0..port_list.len())];
                    if !selected_ports.contains(&port) {
                        selected_ports.push(port);
                    }
                }

                // Toggle failure state for all nodes
                for (port, node) in nodes_guard.iter_mut() {
                    if selected_ports.contains(port) {
                        // Randomly fail/recover selected nodes
                        node.is_responding = rng.random_bool(0.3); // 30% chance to be responding
                    } else {
                        // Non-selected nodes have higher chance to be responding
                        node.is_responding = rng.random_bool(0.9); // 90% chance to be responding
                    }
                }

                let responding_count = nodes_guard.values().filter(|n| n.is_responding).count();
                let total_count = nodes_guard.len();
                println!("Failure simulation: {responding_count}/{total_count} nodes responding");
            }
        }
    }))
}

/// Start a single HTTP server on the given port
async fn start_server(
    port: u16,
    nodes: Arc<Mutex<HashMap<u16, MockNode>>>,
) -> Result<tokio::task::JoinHandle<()>> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = TcpListener::bind(addr).await?;
    println!("Listening on http://{addr}");

    Ok(tokio::spawn(serve(
        listener,
        port,
        nodes,
        Duration::from_secs(CONNECTION_IDLE_TIMEOUT_SECS),
    )))
}

/// Serve `nodes[port]` on `listener` until the task is dropped.
///
/// A connection that sends no complete request header within `idle_timeout`,
/// whether it is new or kept alive after a response, is closed. Otherwise
/// `MAX_CONNECTIONS_PER_SERVER` idle clients would block the port for good.
async fn serve(
    listener: TcpListener,
    port: u16,
    nodes: Arc<Mutex<HashMap<u16, MockNode>>>,
    idle_timeout: Duration,
) {
    // Create builder once per server, not per connection. HTTP/1 only: the
    // protocol-detecting builder waits for the first bytes with no timeout.
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(idle_timeout);
    // Limit concurrent connections per server
    let semaphore = Arc::new(Semaphore::new(MAX_CONNECTIONS_PER_SERVER));

    loop {
        // Taken before accepting, so connections over the limit wait in the
        // listen backlog.
        let permit = Arc::clone(&semaphore)
            .acquire_owned()
            .await
            .expect("the semaphore is never closed");
        match listener.accept().await {
            Ok((tcp, _)) => {
                let nodes = Arc::clone(&nodes);
                let service = service_fn(move |req| handle_request(req, Arc::clone(&nodes), port));
                let conn = builder.serve_connection(TokioIo::new(tcp), service);

                tokio::spawn(async move {
                    if let Err(err) = conn.await
                        && !err.is_timeout()
                    {
                        eprintln!("Connection failed: {err:?}");
                    }
                    drop(permit); // Release semaphore permit
                });
            }
            Err(e) => {
                eprintln!("Failed to accept connection: {e}");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }
}

/// The device name a node of `platform` serves: the requested name, or the
/// platform's own default while the NVIDIA default is still in place.
pub fn platform_device_name(platform_type: &PlatformType, requested: &str) -> String {
    use crate::mock::constants as c;
    if requested != c::DEFAULT_NVIDIA_GPU_NAME {
        return requested.to_string();
    }
    match platform_type {
        PlatformType::Tenstorrent => c::DEFAULT_TENSTORRENT_NAME,
        PlatformType::Furiosa => c::DEFAULT_FURIOSA_NAME,
        PlatformType::Neuron => c::DEFAULT_NEURON_NAME,
        PlatformType::Rebellions => c::DEFAULT_REBELLIONS_NAME,
        PlatformType::AmdGpu => c::DEFAULT_AMD_GPU_NAME,
        PlatformType::Gaudi => c::DEFAULT_GAUDI_NAME,
        PlatformType::Intel => c::DEFAULT_INTEL_GPU_NAME,
        PlatformType::Jetson => c::DEFAULT_JETSON_NAME,
        _ => requested,
    }
    .to_string()
}

/// Start all servers and background tasks
pub async fn start_servers(args: Args) -> Result<()> {
    let port_range = match args.port_range {
        Some(range) => parse_port_range(&range)?,
        None => 10001..=10010,
    };

    let platform_type = PlatformType::from_str(&args.platform);
    let nodes = Arc::new(Mutex::new(HashMap::new()));
    let mut file = File::create(&args.o)?;

    let device_name = platform_device_name(&platform_type, &args.gpu_name);

    // Initialize nodes
    for (instance_counter, port) in (args.start_index..).zip(port_range.clone()) {
        let instance_name = format!("node-{instance_counter:04}");
        let node = MockNode::new(instance_name, device_name.clone(), platform_type.clone());
        nodes.lock().unwrap().insert(port, node);
        writeln!(file, "localhost:{port}").unwrap();
    }

    println!("Outputting server list to {}", args.o);

    // Start background updater task
    let updater_task = start_updater_task(Arc::clone(&nodes));

    // Start failure simulation task if needed
    let failure_task = start_failure_task(Arc::clone(&nodes), args.failure_nodes);

    // Start all servers
    let mut servers = vec![];
    for port in port_range {
        let server = start_server(port, Arc::clone(&nodes)).await?;
        servers.push(server);
    }

    if args.failure_nodes > 0 {
        println!(
            "Started {} servers with background updater (updates every {UPDATE_INTERVAL_SECS}s) and failure simulation ({} nodes)",
            servers.len(),
            args.failure_nodes
        );
    } else {
        println!(
            "Started {} servers with background updater (updates every {UPDATE_INTERVAL_SECS}s)",
            servers.len()
        );
    }

    // Run servers, updater, and failure simulation concurrently
    servers.push(updater_task);
    if let Some(failure_task) = failure_task {
        servers.push(failure_task);
    }
    join_all(servers).await;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::constants::DEFAULT_NVIDIA_GPU_NAME;

    #[test]
    fn test_parse_port_range_single() {
        let result = parse_port_range("8080").unwrap();
        assert_eq!(*result.start(), 8080);
        assert_eq!(*result.end(), 8080);
    }

    #[test]
    fn test_parse_port_range_range() {
        let result = parse_port_range("10001-10010").unwrap();
        assert_eq!(*result.start(), 10001);
        assert_eq!(*result.end(), 10010);
    }

    #[test]
    fn test_parse_port_range_invalid() {
        assert!(parse_port_range("invalid").is_err());
        assert!(parse_port_range("80-70").is_ok()); // Range validation happens elsewhere
        assert!(parse_port_range("").is_err());
    }

    /// Idle clients beyond the connection limit delay a request, they do not
    /// block the port for good.
    #[tokio::test]
    async fn idle_connections_do_not_block_later_requests() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let node = MockNode::new(
            "node-0001".to_string(),
            DEFAULT_NVIDIA_GPU_NAME.to_string(),
            PlatformType::Nvidia,
        );
        let nodes = Arc::new(Mutex::new(HashMap::from([(addr.port(), node)])));
        let server = tokio::spawn(serve(
            listener,
            addr.port(),
            nodes,
            Duration::from_millis(200),
        ));

        let mut idle = Vec::new();
        for _ in 0..MAX_CONNECTIONS_PER_SERVER + 5 {
            idle.push(TcpStream::connect(addr).await.unwrap());
        }

        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut status = [0u8; 15];
        tokio::time::timeout(Duration::from_secs(10), client.read_exact(&mut status))
            .await
            .expect("the request was never served")
            .unwrap();
        assert_eq!(&status, b"HTTP/1.1 200 OK");

        drop(idle);
        server.abort();
    }
}
