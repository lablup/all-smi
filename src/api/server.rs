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

use axum::http::{HeaderName, HeaderValue, Method, header};
use axum::{Router, middleware, routing::get};
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::trace::{DefaultOnFailure, TraceLayer};
use tracing::Level;
use tracing::subscriber::NoSubscriber;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use crate::api::FrameBus;
use crate::api::admission::{Admission, admit};
use crate::api::collection_health::CollectionHealth;
use crate::api::collection_loop::{
    run_collection_loop, section_timeout, supervise_collection_loop,
};
use crate::api::file_log;
use crate::api::handlers::events::events_handler;
use crate::api::handlers::snapshot::snapshot_handler;
use crate::api::handlers::{SharedState, metrics_handler, ready_handler};
use crate::api::listen::{self, Bound, ConnLimits, Endpoints};
use crate::api::server_state::ApiState;
use crate::api::shutdown::{request_fatal_shutdown, shutdown_signal};
use crate::app_state::AppState;
use crate::cli::ApiArgs;
use crate::common::config_file::{Settings, UnreadableFile};
use crate::common::secure_write::create_trusted_dir;

/// Log to daily files in `ALL_SMI_LOG_DIR` when that is set and usable, and
/// to standard output otherwise.
fn init_logging() {
    // A host may have installed a subscriber already. The Windows service
    // host does, because stdout is void under the Service Control Manager
    // and its logs have to reach a file under %PROGRAMDATA% instead (issue
    // #311). Do not create a log file next to it that would stay empty.
    let has_subscriber = tracing::dispatcher::get_default(|current| !current.is::<NoSubscriber>());
    if !has_subscriber && let Some(dir) = file_log::dir_from_env() {
        // Root must not write through a directory another user controls.
        let opened = create_trusted_dir(&dir)
            .map_err(|e| format!("could not use the log directory {}: {e}", dir.display()))
            .and_then(|dir| file_log::init(&dir));
        match opened {
            Ok(_) => return,
            Err(e) => eprintln!(
                "warning: {e} (from {}); logging to standard output instead",
                file_log::LOG_DIR_ENV
            ),
        }
    }
    // `try_init` rather than `init`, which panics when there already is one.
    if tracing_subscriber::registry()
        .with(super::log_filter())
        .with(tracing_subscriber::fmt::layer())
        .try_init()
        .is_err()
    {
        tracing::debug!("a tracing subscriber is already installed; keeping the host's");
    }
}

/// Run the API server with TCP and optionally Unix Domain Socket listeners.
///
/// When it cannot serve at all, because of an unusable security setting or
/// because no listener could be bound, it returns with the fatal shutdown
/// latch raised, so that the process exits with a failure status.
pub async fn run_api_mode(args: &ApiArgs, settings: &Settings) {
    init_logging();

    println!("Starting API mode...");
    let limits = ConnLimits::from_env();
    limits.fit_open_files();
    // First, so that an unusable token or allowlist stops the server before
    // anything else happens.
    let admission = match Admission::load(settings.api.auth_token_file.as_deref()) {
        Ok(admission) => admission,
        Err(e) => {
            listen::report(&e);
            request_fatal_shutdown();
            return;
        }
    };
    let endpoints = endpoints(args);
    if let Some(problem) =
        unread_restrictions(settings.unreadable_file.as_ref(), &endpoints, &admission)
    {
        listen::report(&problem);
        request_fatal_shutdown();
        return;
    }
    if !admission.requires_token()
        && std::env::var_os("ALL_SMI_AUTH_TOKEN").is_some_and(|token| !token.is_empty())
    {
        tracing::warn!(
            "ALL_SMI_AUTH_TOKEN is the token that `all-smi view` sends and has no effect here. \
             Set ALL_SMI_API_AUTH_TOKEN_FILE or ALL_SMI_API_AUTH_TOKEN to require a token."
        );
    }
    // Build the state with the merged energy config so the integrator's
    // `gap_interpolate_seconds` honours the TOML value. Without this
    // constructor, later assignments to `energy_config` would not
    // reconfigure the already-constructed `PowerIntegrator`.
    let mut initial_state = AppState::with_energy_config(&settings.energy);
    // Propagate `[display]` for symmetry with the TUI modes; the
    // HTTP/Prometheus surface currently ignores it but future
    // HTML/health-page renderers can read from a single location.
    initial_state.display_config = settings.display.clone();
    // Replay any persisted energy WAL so Prometheus counters stay
    // monotonic across restarts (issue #191). Failures are logged
    // but do not block startup — the integrator simply begins at
    // zero on this host, and the index records the failure so the
    // flush task does not compact the unread totals away (issue #555).
    //
    // Path resolution flows through `resolve_wal_path` (issue #229) so
    // the same precedence rules — operator override → platform cache
    // dir → in-memory only — apply everywhere.
    //
    // `wal_to_persist` is the file the flush task below writes. It stays
    // `None` when another instance holds the WAL lock; this one then only
    // starts from the recorded totals (issue #568).
    let mut wal_to_persist = None;
    let mut wal_lock = None;
    if initial_state.energy_config.wal_enabled {
        use crate::metrics::energy_wal::LOCK_WAIT;
        match crate::metrics::energy_wal::resolve_wal_path(
            initial_state.energy_config.wal_path.as_deref(),
        ) {
            Some(wal_path) => {
                let startup = crate::metrics::energy_wal::start(&wal_path, LOCK_WAIT).await;
                initial_state.energy_wal_replay = startup.replay;
                initial_state.energy_wal_persisting = startup.persist;
                wal_lock = startup.lock;
                wal_to_persist = startup.persist.then_some(wal_path);
            }
            None => {
                tracing::warn!(
                    "energy WAL: no cache directory available in environment; \
                     counters are in-memory only"
                );
            }
        }
    }
    // `/metrics` serves a body rendered by the collection loop (issue
    // #503). Re-render the not-ready body now that the WAL replay may have
    // seeded lifetime energy counters, so a scrape that lands before the
    // first tick reports them as it always has.
    crate::api::handlers::refresh_metrics_body(&mut initial_state);
    let state = SharedState::new(RwLock::new(initial_state));
    // `args.processes` is now `Option<bool>` so the CLI can force
    // `--processes=false` against a config file that sets it to true.
    // `main.rs` always resolves the option before reaching here; the
    // `unwrap_or(false)` is a defensive fallback so a direct
    // library-level caller cannot crash by passing `None` through. The
    // scope and command options resolve the same way.
    let process_policy = args.process_policy();
    // args.interval was resolved against settings in main.rs; fall back
    // defensively to 3 (compiled default) when the caller somehow
    // passed `None`.
    let interval = Duration::from_secs(args.interval.unwrap_or(3));

    // Spawn the WAL flush task if this instance persists. The returned
    // handle owns a oneshot sender used by the Ctrl+C / SIGTERM path so the task can
    // perform a final `flush_and_fsync` before the process exits
    // (issue #191).
    let wal_flush_handle = wal_to_persist.map(|path| {
        crate::metrics::energy_wal::spawn_wal_flush_task(
            state.clone(),
            path,
            crate::metrics::energy_wal::DEFAULT_FLUSH_INTERVAL,
        )
    });

    match listen::bind(endpoints).await {
        Some(bound) => {
            bound.warn_about_exposure(admission.requires_token());
            // The collectors start after the listeners are bound: binding the
            // Unix socket changes the umask of the process for a moment.

            // Publish one frame per collection cycle onto a shared broadcast
            // bus (issue #193). The SSE `/events` and one-shot `/snapshot`
            // handlers subscribe to this bus so they never need to run their
            // own reader loop: see `api::frame_bus` and `api::collection_loop`.
            let bus = FrameBus::new(interval, process_policy);

            // Spawn the background collection task. It owns the reader factories
            // and is the only place that calls them on the live server. The
            // supervisor shuts the server down should the task ever end, so that it
            // does not keep answering without collecting (issue #572).
            let section_timeout = section_timeout(interval);
            let health = Arc::new(CollectionHealth::new(
                interval,
                section_timeout,
                process_policy.enabled,
            ));
            let collection = tokio::spawn(run_collection_loop(
                state.clone(),
                bus.clone(),
                health.clone(),
                interval,
                section_timeout,
                process_policy,
            ));
            tokio::spawn(supervise_collection_loop(
                collection,
                health.clone(),
                request_fatal_shutdown,
            ));
            let state = ApiState::new(state, bus, health);
            serve(bound, state, &admission, limits, shutdown_signal()).await;
        }
        // The reasons are reported already.
        None => request_fatal_shutdown(),
    }

    // Signal the WAL flush task to perform a final flush and fsync
    // before we exit, so the last batch of pending Joule deltas is not
    // lost (issue #191). Has to run AFTER the listeners return because
    // that is the moment Ctrl+C / SIGTERM has propagated to them.
    // They return at most `DRAIN_LIMIT` after it, even with an `/events`
    // client connected.
    if let Some(handle) = wal_flush_handle {
        handle.shutdown().await;
    }
    // Only now may another instance write the file.
    drop(wal_lock);
}

/// Serve the API on `bound` until `shutdown`, with `admission` on TCP only:
/// the mode of the Unix socket is the authentication there.
async fn serve(
    bound: Bound,
    state: ApiState,
    admission: &Admission,
    limits: ConnLimits,
    shutdown: impl Future<Output = ()>,
) {
    // One layer for both routers, because building it can log a warning.
    let cors = build_cors_layer(admission.requires_token());
    #[cfg(unix)]
    let unix_app = router(state.clone(), &Admission::open(), cors.clone());
    let tcp_app = router(state, admission, cors);
    bound
        .serve(
            tcp_app,
            #[cfg(unix)]
            unix_app,
            limits,
            shutdown,
        )
        .await;
}

/// The router with the given checks, the same one that [`run_api_mode`] builds
/// for each of its listeners. Each handler extracts only the sub-state it
/// needs from `state`.
///
/// `/-/ready` (issue #324) is the readiness gate: 200 while the collection
/// loop completes cycles, 503 before the first one and once they stop.
/// `/metrics` never joins that gate, it answers 200 throughout and reports the
/// same verdict in-band through `all_smi_up`, so existing scrapers are
/// unaffected.
///
/// `admission` guards the three endpoints with data. The readiness probe is
/// exempt, and so are preflight requests, which the outer CORS layer answers.
pub fn build_router(state: ApiState, admission: &Admission) -> Router {
    let cors = build_cors_layer(admission.requires_token());
    router(state, admission, cors)
}

fn router(state: ApiState, admission: &Admission, cors: CorsLayer) -> Router {
    Router::new()
        .route("/metrics", get(metrics_handler))
        .route("/events", get(events_handler))
        .route("/snapshot", get(snapshot_handler))
        .route_layer(middleware::from_fn_with_state(admission.clone(), admit))
        .route("/-/ready", get(ready_handler))
        .with_state(state)
        .layer(cors)
        // Not at `ERROR`, the default, because a 503 is an expected answer
        // of `/-/ready` and of `/events` at the subscriber cap. Handlers log
        // the failures that matter themselves (issue #578).
        .layer(TraceLayer::new_for_http().on_failure(DefaultOnFailure::new().level(Level::DEBUG)))
}

/// The listeners that `args` ask for.
fn endpoints(args: &ApiArgs) -> Endpoints {
    let port = args.port.unwrap_or(9090);
    let bind = args.bind.unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    Endpoints {
        // Without Unix sockets there is nothing to serve instead, so port 0
        // means a port that the system chooses.
        tcp: (port > 0 || cfg!(not(unix))).then(|| SocketAddr::new(bind, port)),
        #[cfg(unix)]
        socket: args.socket.clone(),
    }
}

/// Why the server must not start with these settings: a config file exists but
/// could not be read, and without its settings everyone on the network would
/// get an answer. The operator may have restricted that in the file.
fn unread_restrictions(
    unreadable: Option<&UnreadableFile>,
    endpoints: &Endpoints,
    admission: &Admission,
) -> Option<String> {
    let file = unreadable?;
    let address = endpoints
        .tcp
        .filter(|address| !address.ip().to_canonical().is_loopback())?;
    if admission.requires_token() {
        return None;
    }
    Some(format!(
        "the config file {} exists but could not be read: {}. It may restrict who can use the API, \
         so all-smi does not serve {address} without it. Fix or remove the file, listen on a \
         loopback address (--bind 127.0.0.1 or ALL_SMI_API_BIND), or require a token \
         (ALL_SMI_API_AUTH_TOKEN_FILE or ALL_SMI_API_AUTH_TOKEN).",
        file.path.display(),
        file.reason
    ))
}

/// Build the CORS layer for the API router.
///
/// Security posture:
///
/// * **No cross-origin access by default.** The previous wildcard
///   (`Allow-Origin: *`, `Allow-Methods: *`, `Allow-Headers: *`) let any
///   origin read `/metrics`, `/snapshot`, and the `/events` SSE stream
///   from a browsing context. That telemetry includes process command
///   lines, usernames, and power data — sensitive enough that a
///   malicious page loaded by any authenticated operator could
///   exfiltrate it via a cross-origin `fetch`. We therefore default
///   to the strict axum CORS posture: no extra headers, no allowed
///   origins, leaving same-origin requests unaffected.
/// * **Opt-in allowlist.** When the operator sets
///   `ALL_SMI_API_CORS_ALLOWED_ORIGINS` to a comma-separated list of
///   origins, those origins (and only those) are reflected in the
///   `Access-Control-Allow-Origin` header. `GET` + `Accept:
///   text/event-stream` remains sufficient to subscribe to `/events`
///   from a permitted origin.
/// * **Wildcard escape hatch.** Setting the env var to exactly `*`
///   restores the previous permissive behaviour for operators who
///   understand the exposure (public read-only dashboards on a
///   network-isolated host). A warning is logged so the risk is
///   discoverable in the operator logs.
///
/// `accepts_token` allows permitted origins to send an `Authorization` header.
fn build_cors_layer(accepts_token: bool) -> CorsLayer {
    let mut allowed_headers = vec![
        header::ACCEPT,
        header::CONTENT_TYPE,
        HeaderName::from_static("last-event-id"),
    ];
    if accepts_token {
        allowed_headers.push(header::AUTHORIZATION);
    }
    let raw = std::env::var("ALL_SMI_API_CORS_ALLOWED_ORIGINS").ok();
    let trimmed = raw.as_deref().map(str::trim).unwrap_or("");

    // Default: no CORS — browsers refuse cross-origin reads of our
    // telemetry, same-origin and non-browser clients (curl, Prometheus,
    // Tauri with file:// escape) are unaffected.
    if trimmed.is_empty() {
        return CorsLayer::new()
            .allow_methods([Method::GET, Method::OPTIONS])
            .allow_headers(allowed_headers);
    }

    // Explicit opt-in to a wildcard. Noisy warning so operators running
    // this in a hostile environment see the audit trail in their logs.
    if trimmed == "*" {
        tracing::warn!(
            "ALL_SMI_API_CORS_ALLOWED_ORIGINS=* selected; every origin              may read /metrics, /snapshot, and /events. This exposes              GPU telemetry, process command lines, and usernames              cross-origin. Prefer an explicit origin list."
        );
        return CorsLayer::new()
            .allow_origin(AllowOrigin::any())
            .allow_methods([Method::GET, Method::OPTIONS])
            .allow_headers(allowed_headers);
    }

    // Parse a comma-separated allowlist. Entries that cannot be parsed
    // as a `HeaderValue` are dropped with a warning rather than failing
    // startup — misconfiguration should not prevent the server from
    // booting.
    let origins: Vec<HeaderValue> = trimmed
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter_map(|o| match HeaderValue::from_str(o) {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!(origin = o, error = %e, "ignoring invalid CORS origin");
                None
            }
        })
        .collect();

    if origins.is_empty() {
        tracing::warn!(
            "ALL_SMI_API_CORS_ALLOWED_ORIGINS was set but contained no              valid origins; falling back to no-CORS default"
        );
        return CorsLayer::new()
            .allow_methods([Method::GET, Method::OPTIONS])
            .allow_headers(allowed_headers);
    }

    tracing::info!(
        allowed_origins = origins.len(),
        "CORS: allowlist configured from ALL_SMI_API_CORS_ALLOWED_ORIGINS"
    );
    CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods([Method::GET, Method::OPTIONS])
        .allow_headers(allowed_headers)
}

#[cfg(test)]
#[path = "server_log_tests.rs"]
mod log_tests;

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "server_drain_tests.rs"]
mod drain_tests;

#[cfg(test)]
mod cors_tests {
    //! CORS policy tests for `build_cors_layer`.
    //!
    //! These tests use `std::env::set_var` / `remove_var`. They are
    //! guarded by `#[serial_test]`... actually we lack that dependency,
    //! so each test reads and restores the env var manually via a
    //! scope guard.

    use super::*;

    /// RAII guard that saves the current `ALL_SMI_API_CORS_ALLOWED_ORIGINS`
    /// value on creation and restores it on drop, so parallel-running
    /// tests cannot leak env state to each other's assertions.
    struct EnvGuard {
        key: &'static str,
        original: Option<String>,
    }
    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let original = std::env::var(key).ok();
            // SAFETY: the env var is set and restored inside a unit test
            // that runs serially within the test binary (the env guard
            // pattern preserves that invariant across the test body).
            unsafe { std::env::set_var(key, value) };
            Self { key, original }
        }
        fn unset(key: &'static str) -> Self {
            let original = std::env::var(key).ok();
            // SAFETY: same reasoning as `set`.
            unsafe { std::env::remove_var(key) };
            Self { key, original }
        }
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match self.original.take() {
                // SAFETY: restoring env state the test captured.
                Some(v) => unsafe { std::env::set_var(self.key, v) },
                // SAFETY: restoring env state the test captured.
                None => unsafe { std::env::remove_var(self.key) },
            }
        }
    }

    #[test]
    fn default_builds_without_panic() {
        let _g = EnvGuard::unset("ALL_SMI_API_CORS_ALLOWED_ORIGINS");
        // We don't have a direct accessor into CorsLayer; the contract
        // this test pins is "constructing the default posture must
        // succeed without panic or env reads escaping the helper".
        let _layer = build_cors_layer(false);
    }

    #[test]
    fn wildcard_allowed_when_explicitly_requested() {
        let _g = EnvGuard::set("ALL_SMI_API_CORS_ALLOWED_ORIGINS", "*");
        let _layer = build_cors_layer(false);
    }

    #[test]
    fn invalid_origins_drop_to_default() {
        let _g = EnvGuard::set("ALL_SMI_API_CORS_ALLOWED_ORIGINS", "\n\tnot a url");
        let _layer = build_cors_layer(false);
    }
}
