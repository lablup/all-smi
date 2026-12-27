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

//! State that the SSH strategy shares with its host tasks (issue #565):
//! which hosts are busy, backing off, or connected, and the last completed
//! sample of each. The tasks themselves are in `ssh_collect`.
//!
//! A task may outlive the tick that started it. It owns only an `Arc` of
//! [`SshShared`] and never touches the UI state, and every wait in it is
//! bounded: connect and authentication by `--ssh-timeout-secs`, probes and
//! commands by their own timeouts. A task that waits for the
//! `--ssh-concurrency` semaphore waits for tasks bounded in the same way,
//! and dropping the strategy closes the semaphore.
//!
//! The mutexes are `std` ones and are only locked inside the closures of
//! [`SshShared::with_host`] and [`SshShared::with_backoff`], so no guard
//! can be held across an await.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::Semaphore;

use super::ssh_strategy::SshStrategyConfig;
use crate::app_state::ConnectionStatus;
use crate::common::config::AppConfig;
use crate::device::GpuInfo;
use crate::network::host_backoff::{BackoffTable, backing_off_message, whole_seconds};
use crate::network::ssh_client::{HostKeyVerifier, SshClientError, SshSession};
use crate::network::ssh_target::SshTarget;
use crate::network::ssh_transport::SshTransport;

/// How long one tick waits for host tasks before it publishes.
const SSH_TICK_BUDGET: Duration = Duration::from_millis(AppConfig::REMOTE_SCRAPE_BUDGET_MS);
/// Age after which a sample is no longer shown.
const SSH_SAMPLE_STALE_AFTER: Duration = Duration::from_secs(30);
/// Limit for each `--version` probe.
const SSH_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// Time between probes of a host without a usable tool, or whose last probe
/// timed out.
const SSH_REPROBE_INTERVAL: Duration = Duration::from_secs(60);
/// Shortest wait after a failure that retrying does not fix.
pub(super) const SSH_PERMANENT_FAILURE_RETRY: Duration = Duration::from_secs(300);

/// The intervals above, as values so that tests can shorten them.
#[derive(Clone, Copy, Debug)]
pub(super) struct SshTiming {
    pub(super) tick_budget: Duration,
    pub(super) stale_after: Duration,
    pub(super) probe_timeout: Duration,
    pub(super) reprobe_interval: Duration,
}

impl Default for SshTiming {
    fn default() -> Self {
        Self {
            tick_budget: SSH_TICK_BUDGET,
            stale_after: SSH_SAMPLE_STALE_AFTER,
            probe_timeout: SSH_PROBE_TIMEOUT,
            reprobe_interval: SSH_REPROBE_INTERVAL,
        }
    }
}

/// Last completed result of one host.
pub(super) struct HostSample {
    pub(super) gpus: Vec<GpuInfo>,
    pub(super) status: ConnectionStatus,
    pub(super) at: Instant,
}

/// Last failure that ended or prevented a session.
struct HostFailure {
    message: String,
    permanent: bool,
}

/// Per-host state tracked by the strategy for the lifetime of the view.
pub(super) struct HostState {
    pub(super) session: Option<SshSession>,
    pub(super) transport: SshTransport,
    /// A probe of the last pass timed out, so `transport` may be wrong.
    pub(super) probe_inconclusive: bool,
    pub(super) next_probe_at: Option<Instant>,
    /// A task for this host is running.
    busy: bool,
    pub(super) latest: Option<HostSample>,
    last_failure: Option<HostFailure>,
    /// The device cap was already logged for this session.
    cap_logged: bool,
    /// A collection command has succeeded in this session.
    pub(super) delivered: bool,
}

impl HostState {
    fn new() -> Self {
        Self {
            session: None,
            transport: SshTransport::Unsupported,
            probe_inconclusive: false,
            next_probe_at: None,
            busy: false,
            latest: None,
            last_failure: None,
            cap_logged: false,
            delivered: false,
        }
    }

    /// There is a cached session, and its connection is gone.
    pub(super) fn session_closed(&self) -> bool {
        self.session.as_ref().is_some_and(SshSession::is_closed)
    }
}

/// Everything a host task needs. The strategy and its tasks share it.
pub(super) struct SshShared {
    pub(super) config: SshStrategyConfig,
    pub(super) timing: SshTiming,
    pub(super) semaphore: Semaphore,
    pub(super) verifier: Arc<dyn HostKeyVerifier>,
    hosts: Mutex<HashMap<String, HostState>>,
    backoff: Mutex<BackoffTable>,
}

/// Result of one probe pass.
#[derive(Debug)]
pub(super) struct ProbeReport {
    pub(super) transport: SshTransport,
    /// A probe timed out. That is not the same as "not installed".
    pub(super) inconclusive: bool,
    /// A probe failed in another way, so the session is not usable.
    pub(super) session_error: Option<SshClientError>,
}

/// What a tick does with one host.
pub(super) enum Claim {
    /// Run a task. The guard marks the host busy until it is dropped.
    Collect(BusyGuard),
    /// The task of an earlier tick is still running.
    Busy,
    /// No session, and the next connect is not due yet.
    BackingOff { retry_at: Instant, failures: u32 },
}

/// Marks a host idle again on every way out of its task.
pub(super) struct BusyGuard {
    pub(super) shared: Arc<SshShared>,
    pub(super) target: SshTarget,
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.shared
            .with_host(&self.target.host_id(), |host| host.busy = false);
    }
}

impl SshShared {
    pub(super) fn new(
        config: SshStrategyConfig,
        timing: SshTiming,
        verifier: Arc<dyn HostKeyVerifier>,
    ) -> Self {
        let hosts = config
            .targets
            .iter()
            .map(|t| (t.host_id(), HostState::new()))
            .collect();
        Self {
            semaphore: Semaphore::new(config.concurrency.max(1)),
            config,
            timing,
            verifier,
            hosts: Mutex::new(hosts),
            backoff: Mutex::new(BackoffTable::default()),
        }
    }

    pub(super) fn with_host<R>(
        &self,
        host_id: &str,
        f: impl FnOnce(&mut HostState) -> R,
    ) -> Option<R> {
        let mut hosts = self.hosts.lock().unwrap_or_else(PoisonError::into_inner);
        hosts.get_mut(host_id).map(f)
    }

    pub(super) fn with_backoff<R>(&self, f: impl FnOnce(&mut BackoffTable) -> R) -> R {
        f(&mut self.backoff.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Decide what this tick does with `target`, and mark it busy when that
    /// is a new task.
    pub(super) fn claim(self: &Arc<Self>, target: &SshTarget, now: Instant) -> Claim {
        let host_id = target.host_id();
        self.with_host(&host_id, |host| {
            if host.busy {
                return Claim::Busy;
            }
            // Read under the host lock and after the busy check: a task that
            // has just failed and ended has recorded its failure by now. This
            // is the only place that holds both locks.
            let pending = self.with_backoff(|table| table.pending_backoff(&host_id, now));
            if let (None, Some((remaining, failures))) = (&host.session, pending) {
                return Claim::BackingOff {
                    retry_at: now + remaining,
                    failures,
                };
            }
            host.busy = true;
            Claim::Collect(BusyGuard {
                shared: Arc::clone(self),
                target: target.clone(),
            })
        })
        // Every configured target has an entry.
        .unwrap_or(Claim::Busy)
    }

    /// GPUs and status to publish for a host that is collecting: its last
    /// completed sample, unless that is older than `stale_after`.
    pub(super) fn latest(
        &self,
        target: &SshTarget,
        stale_after: Duration,
    ) -> (Vec<GpuInfo>, ConnectionStatus) {
        let connecting = || (Vec::new(), connecting_status(target));
        self.with_host(&target.host_id(), |host| match &host.latest {
            None => connecting(),
            Some(sample) if sample.at.elapsed() <= stale_after => {
                (sample.gpus.clone(), sample.status.clone())
            }
            // It is connecting, or waits for its turn to. The old sample is
            // the failure before that. The attempt reports its own timeout.
            Some(_) if host.session.is_none() => connecting(),
            Some(_) => {
                let mut status = connecting_status(target);
                status.mark_failure(format!(
                    "timeout: no result within {} s",
                    stale_after.as_secs()
                ));
                (Vec::new(), status)
            }
        })
        .unwrap_or_else(connecting)
    }

    /// Status of a host that was skipped because of its failures. A failure
    /// that needs the operator keeps its own label, so that the chip shows
    /// the cause instead of `backing-off`.
    pub(super) fn backing_off_status(
        &self,
        target: &SshTarget,
        retry_at: Instant,
        failures: u32,
    ) -> ConnectionStatus {
        let remaining = retry_at.saturating_duration_since(Instant::now());
        let message = self
            .with_host(&target.host_id(), |host| match &host.last_failure {
                Some(f) if f.permanent => {
                    format!(
                        "{} (next retry in {}s)",
                        f.message,
                        whole_seconds(remaining)
                    )
                }
                Some(f) => format!(
                    "{}; last error: {}",
                    backing_off_message(remaining, failures),
                    f.message
                ),
                None => backing_off_message(remaining, failures),
            })
            .unwrap_or_else(|| backing_off_message(remaining, failures));
        let mut status = connecting_status(target);
        status.mark_failure(message);
        status.consecutive_failures = failures;
        status
    }

    /// Record a failed connect, or a session that broke, and return the
    /// status to show for it.
    pub(super) fn session_failed(
        &self,
        target: &SshTarget,
        error: &SshClientError,
    ) -> ConnectionStatus {
        let host_id = target.host_id();
        let message = format!("{}: {error}", error.ui_label());
        let permanent = matches!(
            error,
            SshClientError::AuthFailed { .. }
                | SshClientError::HostKeyRejected { .. }
                | SshClientError::NoUsableKey(_)
        );
        let now = Instant::now();
        let failures = self.with_backoff(|table| {
            if permanent {
                table.record_failure_with_floor(&host_id, now, SSH_PERMANENT_FAILURE_RETRY)
            } else {
                table.record_failure(&host_id, now)
            }
        });
        self.with_host(&host_id, |host| {
            host.session = None;
            host.last_failure = Some(HostFailure {
                message: message.clone(),
                permanent,
            });
        });
        let mut status = connecting_status(target);
        status.mark_failure(message);
        status.consecutive_failures = failures;
        status
    }

    /// Whether this is the first truncated device list of the session.
    pub(super) fn first_truncation(&self, host_id: &str) -> bool {
        self.with_host(host_id, |h| !std::mem::replace(&mut h.cap_logged, true))
            .unwrap_or(false)
    }

    /// The session works, so clear the failure history. A mere connect is
    /// not enough: a host that accepts the login and then drops the
    /// connection would otherwise get a login on every tick.
    pub(super) fn session_answered(&self, host_id: &str) {
        self.with_backoff(|table| table.record_success(host_id));
        self.with_host(host_id, |host| host.last_failure = None);
    }

    /// Store the result of a probe pass and schedule the next one.
    pub(super) fn store_probe(
        &self,
        host_id: &str,
        report: &ProbeReport,
        new_session: Option<&SshSession>,
    ) {
        let next = Instant::now() + self.timing.reprobe_interval;
        self.with_host(host_id, |host| {
            // A re-probe that timed out says nothing about the tool that
            // has been working.
            let keep = new_session.is_none()
                && report.inconclusive
                && report.transport == SshTransport::Unsupported;
            if !keep {
                host.transport = report.transport;
            }
            if let Some(session) = new_session {
                host.session = Some(session.clone());
                host.cap_logged = false;
                host.delivered = false;
            }
            host.probe_inconclusive = report.inconclusive;
            host.next_probe_at = (host.transport == SshTransport::Unsupported
                || report.inconclusive)
                .then_some(next);
        });
    }
}

/// Status of a host without a result yet.
pub(super) fn connecting_status(target: &SshTarget) -> ConnectionStatus {
    let mut status = ConnectionStatus::new(target.host_id(), target.display_label());
    status.actual_hostname = Some(target.host.clone());
    status.connection_state = Some("connecting".to_string());
    status
}
