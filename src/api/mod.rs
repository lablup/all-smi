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

/// Bearer token and `Host` checks (issue #563).
pub mod admission;
/// Whether the exported data is current (issue #572).
pub mod collection_health;
pub mod collection_loop;
/// Daily log files for services (issue #578).
pub mod file_log;
pub mod frame_bus;
pub mod handlers;
/// One-way boolean latch used for shutdown and readiness signalling
/// (issue #311).
pub mod latch;
/// Binding and serving with connection limits (issue #563).
pub(crate) mod listen;
pub mod metrics;
pub mod server;
pub mod server_state;
/// Graceful-shutdown and readiness signalling (issue #311).
pub mod shutdown;
/// State of the `/snapshot` fresh-collect fallback (issue #503).
pub(crate) mod snapshot_fallback;
/// Closes connections whose client stops reading (issue #563).
mod stall_timeout;
/// Default path and life cycle of the Unix socket (issue #563).
#[cfg(unix)]
mod unix_socket;

use tracing_subscriber::EnvFilter;

/// What gets logged when `RUST_LOG` is not set.
///
/// `tower_http` at `debug` writes two lines for every request, so a remote
/// client would decide how fast the log grows (issue #578).
pub const DEFAULT_LOG_FILTER: &str = "all_smi=info,tower_http=warn";

/// `RUST_LOG`, or [`DEFAULT_LOG_FILTER`].
pub(crate) fn log_filter() -> EnvFilter {
    EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG_FILTER))
}

pub use frame_bus::FrameBus;
pub use server::*;
// `shutdown` is deliberately not glob re-exported here. Its entry
// points are reached through `api::shutdown::…`, which is how the
// Windows service host imports them; a re-export would be an unused
// import in the binary target, where the module tree is private.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_not_logged_by_default() {
        assert!(!DEFAULT_LOG_FILTER.contains("debug"));
        assert!(!DEFAULT_LOG_FILTER.contains("trace"));
        // A misspelled directive would be an error, not a silent no-op.
        assert!(DEFAULT_LOG_FILTER.parse::<EnvFilter>().is_ok());
    }
}
