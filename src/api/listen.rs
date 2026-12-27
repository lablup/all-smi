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

//! The listeners of `all-smi api`: binding them, and serving connections on
//! them with bounded resources (issue #563).
//!
//! `axum::serve` sets no timeouts and accepts without a limit, so clients that
//! connect and stay silent, or never read, could use up the file descriptors
//! that the collectors in this process need as well. [`serve`] replaces it.

use std::fmt::Debug;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::serve::Listener;
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use hyper_util::service::TowerToHyperService;
use tokio::net::TcpListener;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::api::latch::Latch;
use crate::api::shutdown::{mark_serving, serve_until};
use crate::api::stall_timeout::StallTimeout;
#[cfg(unix)]
use crate::api::unix_socket::{self, SocketListener};
use crate::utils::fd_limit::{fits_nofile_limit, raise_nofile_soft_limit};

/// Default cap on open connections. Above the 256 `/events` subscribers, and
/// below the usual limit of 1024 file descriptors with room for the
/// collectors.
const DEFAULT_MAX_CONNECTIONS: usize = 512;

const MAX_CONNECTIONS_ENV: &str = "ALL_SMI_API_MAX_CONNECTIONS";

/// How long a client may take to send a request head. hyper starts this timer
/// whenever it waits for one, so it also closes idle keep-alive connections.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a client may take none of the data that is waiting for it.
const WRITE_STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Bytes buffered per connection and direction, which also bounds the size of
/// a request head. hyper's default is about 400 KiB.
const MAX_BUFFER_BYTES: usize = 64 * 1024;

/// Most connections set aside for the Unix socket when TCP is served as well.
#[cfg(unix)]
const UNIX_RESERVED_CONNECTIONS: usize = 16;

/// Bounds on the connections of all listeners together.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ConnLimits {
    /// 0 means no limit.
    pub max_connections: usize,
    pub header_read_timeout: Duration,
    pub write_stall_timeout: Duration,
}

impl ConnLimits {
    pub(crate) fn from_env() -> Self {
        Self {
            max_connections: limit_from_env(MAX_CONNECTIONS_ENV, DEFAULT_MAX_CONNECTIONS),
            header_read_timeout: HEADER_READ_TIMEOUT,
            write_stall_timeout: WRITE_STALL_TIMEOUT,
        }
    }

    /// Raise the soft limit on open files, and warn when the connections and
    /// the collectors do not fit in it even so.
    pub(crate) fn fit_open_files(&self) {
        let soft_limit = raise_nofile_soft_limit();
        if let Some(warning) = self.open_files_warning(soft_limit) {
            tracing::warn!("{warning}");
        }
    }

    fn open_files_warning(&self, soft_limit: Option<u64>) -> Option<String> {
        let max = self.max_connections;
        let soft = soft_limit.filter(|_| !fits_nofile_limit(soft_limit, max))?;
        Some(format!(
            "{max} connections do not fit in the limit of {soft} open files, so that clients \
             could keep the collectors from working. Raise the limit, or lower \
             {MAX_CONNECTIONS_ENV}."
        ))
    }

    /// Split the connections into one pool for TCP and one for the Unix
    /// socket, so that clients on the network cannot lock out local ones. A
    /// listener needs a permit to wait for a client at all, so each gets at
    /// least one, also when the total is 1.
    #[cfg(unix)]
    fn pools(&self) -> [Option<Arc<Semaphore>>; 2] {
        match self.max_connections {
            0 => [None, None],
            max => {
                let unix = (max / 2).clamp(1, UNIX_RESERVED_CONNECTIONS);
                let tcp = (max - unix).max(1);
                [semaphore(tcp), semaphore(unix)]
            }
        }
    }
}

/// A semaphore with `limit` permits, or `None` for 0, which means no limit.
pub(crate) fn semaphore(limit: usize) -> Option<Arc<Semaphore>> {
    // `Semaphore::new` panics above its maximum.
    (limit > 0).then(|| Arc::new(Semaphore::new(limit.min(Semaphore::MAX_PERMITS))))
}

/// A limit from the environment. A value that is not a number keeps `default`
/// with a warning, so that a mistake never removes the limit.
pub(crate) fn limit_from_env(var: &str, default: usize) -> usize {
    let Some(value) = std::env::var_os(var) else {
        return default;
    };
    let value = value.to_string_lossy();
    parse_limit(&value, default).unwrap_or_else(|e| {
        tracing::warn!(
            value = %value.escape_debug(),
            error = %e,
            "{var} is not a valid number; using the default of {default}"
        );
        default
    })
}

/// An empty value counts as unset, as in the shipped environment file.
fn parse_limit(value: &str, default: usize) -> Result<usize, std::num::ParseIntError> {
    match value.trim() {
        "" => Ok(default),
        value => value.parse(),
    }
}

/// Where to listen.
#[derive(Debug, Clone)]
pub(crate) struct Endpoints {
    pub tcp: Option<SocketAddr>,
    /// The `--socket` value; empty for the default path.
    #[cfg(unix)]
    pub socket: Option<String>,
}

impl Endpoints {
    fn is_empty(&self) -> bool {
        #[cfg(unix)]
        if self.socket.is_some() {
            return false;
        }
        self.tcp.is_none()
    }
}

/// The listeners that could be bound, at least one.
pub(crate) struct Bound {
    tcp: Option<TcpListener>,
    #[cfg(unix)]
    unix: Option<SocketListener>,
}

/// Bind each endpoint on its own, so that a problem with one leaves the other
/// serving. Returns `None`, with the reasons reported, when none is left.
pub(crate) async fn bind(endpoints: Endpoints) -> Option<Bound> {
    if endpoints.is_empty() {
        report("No listeners configured. Use --port or --socket to specify a listener.");
        return None;
    }
    let tcp = match endpoints.tcp {
        Some(address) => bind_tcp(address).await,
        None => None,
    };
    #[cfg(unix)]
    let unix = match endpoints.socket {
        Some(configured) => bind_unix(&configured).await,
        None => None,
    };

    let any = tcp.is_some();
    #[cfg(unix)]
    let any = any || unix.is_some();
    if !any {
        return None;
    }
    mark_serving();
    Some(Bound {
        tcp,
        #[cfg(unix)]
        unix,
    })
}

async fn bind_tcp(address: SocketAddr) -> Option<TcpListener> {
    match TcpListener::bind(address).await {
        Ok(listener) => {
            // The port differs from the requested one when that was 0.
            let address = listener.local_addr().unwrap_or(address);
            tracing::info!("API server listening on {address}");
            Some(listener)
        }
        Err(e) => {
            report(&format!("Failed to bind TCP listener on {address}: {e}"));
            None
        }
    }
}

#[cfg(unix)]
async fn bind_unix(configured: &str) -> Option<SocketListener> {
    let path = match unix_socket::resolve_path(configured) {
        Ok(path) => path,
        Err(e) => {
            report(&format!("No usable default path for the Unix socket: {e}"));
            return None;
        }
    };
    match unix_socket::bind(path.clone()).await {
        Ok(listener) => {
            tracing::info!("API server listening on Unix socket: {}", path.display());
            Some(listener)
        }
        Err(e) => {
            report(&format!(
                "Failed to bind Unix socket at {}: {e}",
                path.display()
            ));
            None
        }
    }
}

/// Report a startup error in the log and on standard error, because the log
/// may go to a file.
pub(crate) fn report(message: &str) {
    tracing::error!("{message}");
    eprintln!("Error: {message}");
}

/// What to warn about when the TCP listener is on `bind`.
fn exposure_warning(bind: IpAddr, requires_token: bool) -> Option<&'static str> {
    let bind = bind.to_canonical();
    if requires_token {
        (!bind.is_loopback()).then_some(
            "the bearer token and the metrics travel unencrypted. Put a reverse proxy that \
             terminates TLS in front, and bind to a loopback address with --bind.",
        )
    } else {
        bind.is_unspecified().then_some(
            "the API is reachable on every network interface without authentication. Restrict it \
             with --bind (ALL_SMI_API_BIND), require a token with ALL_SMI_API_AUTH_TOKEN_FILE, or \
             serve only a Unix socket with --port 0 --socket.",
        )
    }
}

impl Bound {
    /// Log a warning when the TCP listener is more exposed than it looks.
    pub(crate) fn warn_about_exposure(&self, requires_token: bool) {
        if let Some(Ok(address)) = self.tcp.as_ref().map(TcpListener::local_addr)
            && let Some(warning) = exposure_warning(address.ip(), requires_token)
        {
            tracing::warn!("{address}: {warning}");
        }
    }

    /// Serve `tcp_app` and `unix_app` on their listeners until `shutdown`,
    /// with a bounded drain.
    pub(crate) async fn serve(
        self,
        tcp_app: Router,
        #[cfg(unix)] unix_app: Router,
        limits: ConnLimits,
        shutdown: impl Future<Output = ()>,
    ) {
        #[cfg(unix)]
        if let Some(unix) = self.unix {
            if let Some(tcp) = self.tcp {
                serve_both((tcp, tcp_app), (unix, unix_app), limits, shutdown).await;
            } else {
                serve_one("Unix socket", unix, unix_app, limits, shutdown).await;
            }
            return;
        }
        if let Some(tcp) = self.tcp {
            serve_one("TCP", tcp, tcp_app, limits, shutdown).await;
        }
    }
}

/// Serve one listener until `shutdown`, with a bounded drain.
pub(crate) async fn serve_one<L>(
    name: &str,
    listener: L,
    app: Router,
    limits: ConnLimits,
    shutdown: impl Future<Output = ()>,
) where
    L: Listener,
    L::Addr: Debug,
{
    let permits = semaphore(limits.max_connections);
    serve_until(shutdown, |stop| {
        serve(name, listener, app, stop, limits, permits)
    })
    .await;
}

/// Serve two listeners until `shutdown`. Both drain, within one limit.
#[cfg(unix)]
pub(crate) async fn serve_both<U>(
    (tcp, tcp_app): (TcpListener, Router),
    (unix, unix_app): (U, Router),
    limits: ConnLimits,
    shutdown: impl Future<Output = ()>,
) where
    U: Listener,
    U::Addr: Debug,
{
    let [tcp_permits, unix_permits] = limits.pools();
    serve_until(shutdown, |stop| async move {
        tokio::join!(
            serve("TCP", tcp, tcp_app, stop.clone(), limits, tcp_permits),
            serve("Unix socket", unix, unix_app, stop, limits, unix_permits),
        );
    })
    .await;
}

/// Serve `listener` until `stop` is raised and the open requests are done.
///
/// HTTP/1 only, as `axum::serve` was in this build. Accept errors are left to
/// axum's [`Listener`] implementations, which wait a second before retrying
/// when the process is out of file descriptors.
async fn serve<L>(
    name: &str,
    mut listener: L,
    app: Router,
    stop: Latch,
    limits: ConnLimits,
    permits: Option<Arc<Semaphore>>,
) where
    L: Listener,
    L::Addr: Debug,
{
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .max_buf_size(MAX_BUFFER_BYTES)
        .header_read_timeout(limits.header_read_timeout);
    let graceful = GracefulShutdown::new();
    let mut limit_reported = false;
    let stopped = stop.wait();
    tokio::pin!(stopped);

    loop {
        // The permit comes first, so that clients over the limit wait in the
        // kernel's listen queue and cost this process no file descriptor.
        let next = async {
            let permit = acquire(name, permits.as_ref(), &mut limit_reported).await;
            (permit, listener.accept().await)
        };
        let (permit, (io, peer)) = tokio::select! {
            biased;
            () = &mut stopped => break,
            next = next => next,
        };
        let service = TowerToHyperService::new(app.clone());
        let io = TokioIo::new(StallTimeout::new(io, limits.write_stall_timeout));
        let connection = graceful.watch(builder.serve_connection(io, service));
        tokio::spawn(async move {
            // Also the normal end of a connection that timed out.
            if let Err(e) = connection.await {
                tracing::trace!("connection from {peer:?} ended: {e}");
            }
            drop(permit);
        });
    }
    // New clients get an error at once instead of waiting for the drain, and
    // the next server can take over the address.
    drop(listener);
    graceful.shutdown().await;
}

/// Take a permit, or `None` when there is no limit. Reports the first time
/// that none is free, because clients then only see a server that does not
/// answer.
async fn acquire(
    name: &str,
    permits: Option<&Arc<Semaphore>>,
    reported: &mut bool,
) -> Option<OwnedSemaphorePermit> {
    let permits = permits?;
    if let Ok(permit) = permits.clone().try_acquire_owned() {
        return Some(permit);
    }
    if !*reported {
        *reported = true;
        tracing::warn!(
            "{name}: the limit on open connections is reached; new clients wait until one \
             closes. {MAX_CONNECTIONS_ENV} changes the limit. This is reported once."
        );
    }
    // The semaphore is never closed, so this cannot fail.
    permits.clone().acquire_owned().await.ok()
}

#[cfg(test)]
#[path = "listen_tests.rs"]
mod tests;
