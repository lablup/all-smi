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

//! Tests for [`super`] against the loopback server in
//! `crate::network::ssh_test_server`.
//!
//! Nothing depends on how fast a task is: a tick that must complete has a
//! budget of 60 s and returns as soon as its tasks end, and a tick that must
//! not wait has a host that never answers before the test releases it.

use super::*;
use crate::app_state::ConnectionStatus;
use crate::device::GpuInfo;
use crate::network::host_backoff::BACKOFF_AFTER_FAILURES;
use crate::network::nvidia_smi_shim::parse_nvidia_smi_csv;
use crate::network::ssh_client::{ConnectParams, DEFAULT_INACTIVITY, SshSession};
use crate::network::ssh_host_key::PermissiveVerifier;
use crate::network::ssh_test_server::{
    AuthMode, ExecReply, TestIdentity, TestSshServer, loopback_target, wait_until,
};
use crate::network::ssh_transport::SshTransport;
use crate::parsing::sanitize::MAX_DEVICES_PER_TYPE;
use crate::snapshot::options::Snapshot;
use crate::view::data_collection::ssh_collect::probe_transport;
use crate::view::data_collection::ssh_host::SSH_PERMANENT_FAILURE_RETRY;

const INTERVAL: Duration = Duration::from_secs(3);
const LONG: Duration = Duration::from_secs(60);

fn patient() -> SshTiming {
    SshTiming {
        tick_budget: LONG,
        stale_after: LONG,
        probe_timeout: LONG,
        reprobe_interval: LONG,
    }
}

/// Ticks that do not wait for a slow host.
fn impatient() -> SshTiming {
    SshTiming {
        tick_budget: Duration::from_millis(300),
        ..patient()
    }
}

struct Fixture {
    identity: TestIdentity,
    strategy: SshStrategy,
}

fn config(targets: Vec<SshTarget>, identity: &TestIdentity) -> SshStrategyConfig {
    SshStrategyConfig {
        targets,
        explicit_key: Some(identity.path.clone()),
        strict_host_key: StrictHostKey::No,
        // Not used by this policy, and never the real one.
        known_hosts: Some(identity.path.with_file_name("known_hosts")),
        connect_timeout: LONG,
        fallback_policy: SshFallbackPolicy::default(),
        concurrency: 8,
    }
}

fn fixture(targets: Vec<SshTarget>, timing: SshTiming) -> Fixture {
    let identity = TestIdentity::new();
    let strategy = SshStrategy::with_timing(config(targets, &identity), timing);
    Fixture { identity, strategy }
}

impl Fixture {
    async fn tick(&self) -> CollectionData {
        self.strategy.collect_all(INTERVAL).await
    }

    /// For ticks that would hang without the budget.
    async fn tick_within_10s(&self) -> CollectionData {
        tokio::time::timeout(Duration::from_secs(10), self.tick())
            .await
            .expect("the tick must end at its budget")
    }

    /// Consecutive failures in the back-off table.
    fn failures(&self, target: &SshTarget) -> Option<u32> {
        self.strategy.shared.with_backoff(|b| {
            b.get(&target.host_id())
                .map(|entry| entry.consecutive_failures)
        })
    }

    async fn wait_for_close(&self, target: &SshTarget) {
        wait_until("the client notices the close", || {
            self.strategy
                .shared
                .with_host(&target.host_id(), |h| h.session_closed())
                .unwrap()
        })
        .await;
    }

    fn transport(&self, target: &SshTarget) -> SshTransport {
        self.strategy
            .shared
            .with_host(&target.host_id(), |h| h.transport)
            .unwrap()
    }

    fn expire_backoff(&self) {
        self.strategy.shared.with_backoff(|b| b.expire_all());
    }

    /// Wait for the detached tasks of earlier ticks.
    async fn settle(&self) {
        wait_until("host tasks end", || {
            Arc::strong_count(&self.strategy.shared) == 1
        })
        .await;
    }
}

fn state(status: &ConnectionStatus) -> &str {
    status.connection_state.as_deref().unwrap_or("")
}

fn error(status: &ConnectionStatus) -> &str {
    status.last_error.as_deref().unwrap_or("")
}

fn gpus(count: usize) -> Vec<GpuInfo> {
    let csv: String = (0..count)
        .map(|i| format!("{i}, GPU-{i}, Test GPU, 1, 42, 1, 2, 30, 1000, 100\n"))
        .collect();
    parse_nvidia_smi_csv(&csv, "remote", "remote", "t").unwrap()
}

fn snapshot_json(count: usize) -> String {
    let mut snapshot = Snapshot::new("remote".to_string());
    snapshot.gpus = Some(gpus(count));
    serde_json::to_string(&snapshot).unwrap()
}

const VERSION: &str = "all-smi 0.31.3\n";

fn is_version(cmd: &str) -> bool {
    cmd == "all-smi --version"
}

/// A host with a native all-smi and `count` GPUs.
fn healthy(count: usize) -> impl Fn(&str) -> ExecReply + Send + Sync + 'static {
    let snapshot = snapshot_json(count);
    move |cmd| {
        let out = if is_version(cmd) { VERSION } else { &snapshot };
        ExecReply::Exit(0, out.to_string())
    }
}

/// Like [`healthy`], but the snapshot waits for `TestSshServer::release`.
fn held(count: usize) -> impl Fn(&str) -> ExecReply + Send + Sync + 'static {
    let snapshot = snapshot_json(count);
    move |cmd| {
        if is_version(cmd) {
            ExecReply::Exit(0, VERSION.to_string())
        } else {
            ExecReply::AfterRelease(0, snapshot.clone())
        }
    }
}

/// A host without any usable tool.
fn bare(_cmd: &str) -> ExecReply {
    ExecReply::Exit(127, String::new())
}

/// A loopback port that refuses connections.
fn refused_target() -> SshTarget {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    loopback_target(listener.local_addr().unwrap().port())
}

#[tokio::test]
async fn slow_host_does_not_delay_the_tick() {
    let fast = TestSshServer::start(AuthMode::Accept, healthy(2)).await;
    let slow = TestSshServer::start(AuthMode::Accept, held(1)).await;
    let f = fixture(vec![slow.target(), fast.target()], impatient());
    // The slow host never answers, so every return is due to the budget. The
    // fast one may need several ticks on a busy machine.
    let deadline = Instant::now() + LONG;
    let data = loop {
        // Well below the 15 s after which the command of the slow host fails.
        let data = tokio::time::timeout(Duration::from_secs(10), f.tick())
            .await
            .expect("the tick must not wait for the slow host");
        if data.connection_statuses[1].is_connected || Instant::now() > deadline {
            break data;
        }
    };
    assert_eq!(data.gpu_info.len(), 2);
    let ids: Vec<&str> = data
        .connection_statuses
        .iter()
        .map(|s| s.host_id.as_str())
        .collect();
    assert_eq!(ids, [slow.target().host_id(), fast.target().host_id()]);
    assert!(!data.connection_statuses[0].is_connected);
    assert_eq!(state(&data.connection_statuses[0]), "connecting");
}

#[tokio::test]
async fn busy_host_is_not_respawned_and_its_late_sample_is_published() {
    let slow = TestSshServer::start(AuthMode::Accept, held(1)).await;
    let f = fixture(vec![slow.target()], impatient());
    let snapshots = || slow.requests_of("all-smi snapshot");
    assert!(f.tick().await.gpu_info.is_empty());
    wait_until("the first task asks for a snapshot", || snapshots() > 0).await;
    for _ in 0..3 {
        assert!(f.tick().await.gpu_info.is_empty());
    }
    // A second task would reuse the session, so count commands as well.
    assert_eq!(snapshots(), 1, "a busy host must not get a second task");
    assert_eq!(slow.accepted(), 1);

    slow.release();
    f.settle().await;
    // The sample of the late task is there before any new task runs.
    let (gpus, status) = f.strategy.shared.latest(&slow.target(), LONG);
    assert_eq!(gpus.len(), 1);
    assert!(status.is_connected);
    let data = f.tick().await;
    assert_eq!(data.gpu_info.len(), 1);
    assert!(data.connection_statuses[0].is_connected);
    assert_eq!(slow.accepted(), 1);
}

#[tokio::test]
async fn stale_sample_of_a_busy_host_becomes_a_timeout() {
    let server = TestSshServer::start(AuthMode::Accept, healthy(1)).await;
    let f = fixture(vec![server.target()], patient());
    assert_eq!(f.tick().await.gpu_info.len(), 1);
    tokio::time::sleep(Duration::from_millis(20)).await;
    let (gpus, status) = f
        .strategy
        .shared
        .latest(&server.target(), Duration::from_millis(1));
    assert!(gpus.is_empty());
    assert!(!status.is_connected);
    assert_eq!(state(&status), "timeout");

    // Without a session the host is on its way to a new one, for example
    // after a long back-off.
    f.strategy
        .shared
        .with_host(&server.target().host_id(), |h| h.session = None);
    let (_, status) = f
        .strategy
        .shared
        .latest(&server.target(), Duration::from_millis(1));
    assert_eq!(state(&status), "connecting");
}

#[tokio::test]
async fn failed_connect_backs_off() {
    let target = refused_target();
    let f = fixture(vec![target.clone()], patient());
    let failures = |f: &Fixture| {
        f.strategy
            .shared
            .with_backoff(|b| b.get(&target.host_id()).unwrap().consecutive_failures)
    };
    for tick in 1..=BACKOFF_AFTER_FAILURES {
        let data = f.tick().await;
        assert_eq!(state(&data.connection_statuses[0]), "disconnected");
        assert_eq!(failures(&f), tick);
    }
    // The window is 2 s. Push it out, so that a slow machine cannot leave it.
    f.strategy.shared.with_backoff(|b| {
        b.record_failure_with_floor(&target.host_id(), Instant::now(), LONG);
    });
    let before = failures(&f);
    let data = f.tick().await;
    let status = &data.connection_statuses[0];
    assert_eq!(state(status), "backing-off");
    assert!(
        error(status).contains("last error: disconnected"),
        "{status:?}"
    );
    assert_eq!(failures(&f), before, "a host in back-off is not contacted");

    f.expire_backoff();
    let data = f.tick().await;
    assert_eq!(state(&data.connection_statuses[0]), "disconnected");
    assert_eq!(failures(&f), before + 1);
}

#[tokio::test]
async fn auth_failure_waits_for_the_long_floor() {
    let server = TestSshServer::start(AuthMode::Reject, bare).await;
    let f = fixture(vec![server.target()], patient());
    let before = Instant::now();
    let data = f.tick().await;
    assert_eq!(state(&data.connection_statuses[0]), "auth-failed");
    let entry = f
        .strategy
        .shared
        .with_backoff(|b| *b.get(&server.target().host_id()).unwrap());
    assert!(entry.next_attempt >= before + SSH_PERMANENT_FAILURE_RETRY);

    let data = f.tick().await;
    let status = &data.connection_statuses[0];
    assert_eq!(state(status), "auth-failed");
    assert!(error(status).contains("(next retry in "), "{status:?}");
    assert_eq!(server.accepted(), 1);
}

#[tokio::test]
async fn rejected_host_key_keeps_its_reason_while_backing_off() {
    let server = TestSshServer::start(AuthMode::Accept, healthy(1)).await;
    let identity = TestIdentity::new();
    let mut config = config(vec![server.target()], &identity);
    config.strict_host_key = StrictHostKey::Yes;
    std::fs::write(config.known_hosts.as_ref().unwrap(), "").unwrap();
    let strategy = SshStrategy::with_timing(config, patient());
    let f = Fixture { identity, strategy };
    f.tick().await;
    let data = f.tick().await;
    let status = &data.connection_statuses[0];
    assert_eq!(state(status), "host-key-rejected");
    assert!(error(status).contains("host is not in known_hosts (next retry in "));
    assert_eq!(server.accepted(), 1);
}

#[tokio::test]
async fn missing_key_waits_for_the_long_floor() {
    let f = fixture(vec![refused_target()], patient());
    std::fs::remove_file(&f.identity.path).unwrap();
    f.tick().await;
    let data = f.tick().await;
    let message = error(&data.connection_statuses[0]);
    assert!(message.starts_with("no-key: "), "{message}");
    assert!(message.contains(f.identity.path.to_str().unwrap()));
    assert_eq!(state(&data.connection_statuses[0]), "no-key");
    assert!(message.contains("(next retry in "), "{message}");
}

/// A host that accepts the login and then drops the connection is a
/// failing host too: the login alone must not reset its history.
#[tokio::test]
async fn sessions_that_break_on_every_command_back_off() {
    let server = TestSshServer::start(AuthMode::Accept, |cmd| {
        if is_version(cmd) {
            ExecReply::Exit(0, VERSION.to_string())
        } else {
            ExecReply::Close
        }
    })
    .await;
    let f = fixture(vec![server.target()], patient());
    for _ in 0..BACKOFF_AFTER_FAILURES {
        let data = f.tick().await;
        assert!(!data.connection_statuses[0].is_connected);
    }
    let failures = f.strategy.shared.with_backoff(|b| {
        b.get(&server.target().host_id())
            .map(|e| e.consecutive_failures)
    });
    assert_eq!(failures, Some(BACKOFF_AFTER_FAILURES));

    // It recovers, and that clears the history.
    server.set_script(healthy(1));
    f.expire_backoff();
    assert_eq!(f.tick().await.gpu_info.len(), 1);
    let entry = f
        .strategy
        .shared
        .with_backoff(|b| b.get(&server.target().host_id()).copied());
    assert_eq!(entry, None);
}

/// The server closes the connection between ticks. Without data from the
/// host that counts as a failure, whether its probes answered or not.
#[tokio::test]
async fn sessions_closed_without_data_back_off() {
    let hang = |_: &str| ExecReply::Hang;
    for (name, server) in [
        (
            "answers",
            TestSshServer::start(AuthMode::Accept, bare).await,
        ),
        ("hangs", TestSshServer::start(AuthMode::Accept, hang).await),
        (
            "command fails",
            TestSshServer::start(AuthMode::Accept, |cmd| {
                let status = u32::from(!is_version(cmd));
                ExecReply::Exit(status, VERSION.to_string())
            })
            .await,
        ),
    ] {
        let target = server.target();
        let timing = SshTiming {
            probe_timeout: if name == "hangs" {
                Duration::from_millis(500)
            } else {
                LONG
            },
            ..patient()
        };
        let f = fixture(vec![target.clone()], timing);
        for round in 1..=BACKOFF_AFTER_FAILURES {
            f.tick().await;
            assert_eq!(server.accepted() as u32, round, "{name}");
            server.close_connections();
            f.wait_for_close(&target).await;
            let data = f.tick().await;
            assert_eq!(state(&data.connection_statuses[0]), "disconnected");
            assert_eq!(f.failures(&target), Some(round), "{name}");
        }
    }
}

/// A host that serves its data and then closes the connection keeps being
/// asked: backing off would hide data that it delivers.
#[tokio::test]
async fn sessions_closed_after_data_do_not_back_off() {
    let server = TestSshServer::start(AuthMode::Accept, healthy(1)).await;
    let target = server.target();
    let f = fixture(vec![target.clone()], patient());
    for round in 1..=4 {
        assert_eq!(f.tick().await.gpu_info.len(), 1);
        assert_eq!(server.accepted(), round);
        server.close_connections();
        f.wait_for_close(&target).await;
    }
    assert_eq!(f.failures(&target), None);
}

/// An unsupported host whose session lives on has a clean history.
#[tokio::test]
async fn surviving_unsupported_session_clears_the_history() {
    let server = TestSshServer::start(AuthMode::Accept, bare).await;
    let target = server.target();
    let f = fixture(vec![target.clone()], patient());
    f.strategy.shared.with_backoff(|b| {
        b.record_failure(&target.host_id(), Instant::now());
    });
    f.tick().await;
    assert_eq!(f.failures(&target), Some(1), "nothing is proven yet");
    f.tick().await;
    assert_eq!(f.failures(&target), None);
}

#[tokio::test]
async fn host_whose_probes_time_out_is_not_connected() {
    let server = TestSshServer::start(AuthMode::Accept, |_| ExecReply::Hang).await;
    let timing = SshTiming {
        probe_timeout: Duration::from_millis(500),
        ..patient()
    };
    let f = fixture(vec![server.target()], timing);
    for _ in 0..2 {
        let data = f.tick().await;
        let status = &data.connection_statuses[0];
        assert!(!status.is_connected);
        assert_eq!(state(status), "timeout");
        assert!(error(status).contains("version probe"), "{status:?}");
    }
    assert_eq!(server.accepted(), 1, "the session is kept");
}

/// A lost session must not leave the last good sample on screen.
#[tokio::test]
async fn back_off_hides_the_last_healthy_sample() {
    let server = TestSshServer::start(AuthMode::Accept, healthy(1)).await;
    let target = server.target();
    let f = fixture(vec![target.clone()], patient());
    assert_eq!(f.tick().await.gpu_info.len(), 1);
    f.strategy.shared.with_backoff(|b| {
        b.record_failure_with_floor(&target.host_id(), Instant::now(), LONG);
    });
    // With a session, the back-off does not apply.
    assert_eq!(f.tick().await.gpu_info.len(), 1);

    server.set_script(|_| ExecReply::Close);
    f.tick().await;
    f.strategy.shared.with_backoff(|b| {
        b.record_failure_with_floor(&target.host_id(), Instant::now(), LONG);
    });
    let data = f.tick().await;
    assert!(data.gpu_info.is_empty());
    assert_eq!(state(&data.connection_statuses[0]), "backing-off");
}

#[tokio::test]
async fn waiting_for_the_semaphore_is_not_a_failure() {
    let waiter = TestSshServer::start(AuthMode::Accept, healthy(1)).await;
    let identity = TestIdentity::new();
    let mut config = config(vec![waiter.target()], &identity);
    config.concurrency = 1;
    let strategy = SshStrategy::with_timing(config, impatient());
    let f = Fixture { identity, strategy };
    // Take the only permit, so that the host does not get its turn.
    let permit = f.strategy.shared.semaphore.acquire().await.unwrap();
    f.tick_within_10s().await;
    let data = f.tick_within_10s().await;
    drop(permit);
    let status = &data.connection_statuses[0];
    assert_eq!(state(status), "connecting");
    assert_eq!(status.last_error, None);
    assert_eq!(waiter.accepted(), 0);
    let entry = f
        .strategy
        .shared
        .with_backoff(|b| b.get(&waiter.target().host_id()).copied());
    assert_eq!(entry, None);
}

/// Dropping the strategy ends the tasks that wait for a permit, and a
/// running one keeps only the shared state alive until it ends.
#[tokio::test]
async fn dropping_the_strategy_releases_waiting_hosts() {
    let server = TestSshServer::start(AuthMode::Accept, healthy(1)).await;
    let f = fixture(vec![server.target()], impatient());
    let shared = Arc::clone(&f.strategy.shared);
    let permits = shared.semaphore.acquire_many(8).await.unwrap();
    f.tick_within_10s().await;
    assert_eq!(Arc::strong_count(&shared), 3);
    drop(f);
    wait_until("the waiting task ends", || Arc::strong_count(&shared) == 1).await;
    drop(permits);
    assert_eq!(server.accepted(), 0);
}

#[tokio::test]
async fn unsupported_host_is_reprobed() {
    let server = TestSshServer::start(AuthMode::Accept, bare).await;
    let target = server.target();
    let timing = SshTiming {
        reprobe_interval: Duration::from_millis(50),
        ..patient()
    };
    let f = fixture(vec![target.clone()], timing);
    let data = f.tick().await;
    assert!(data.connection_statuses[0].is_connected);
    assert!(error(&data.connection_statuses[0]).starts_with("unsupported: no all-smi"));
    assert_eq!(f.transport(&target), SshTransport::Unsupported);

    server.set_script(healthy(1));
    tokio::time::sleep(Duration::from_millis(60)).await;
    let data = f.tick().await;
    assert_eq!(f.transport(&target), SshTransport::Native);
    assert_eq!(data.gpu_info.len(), 1);
    assert_eq!(server.accepted(), 1, "the session is kept");
}

#[tokio::test]
async fn probe_timeout_marks_report_inconclusive() {
    let server = TestSshServer::start(AuthMode::Accept, |_| ExecReply::Hang).await;
    let identity = TestIdentity::new();
    let params = ConnectParams {
        target: server.target(),
        explicit_key: Some(identity.path.clone()),
        connect_timeout: LONG,
        inactivity: DEFAULT_INACTIVITY,
    };
    let session = match SshSession::connect(params, Arc::new(PermissiveVerifier)).await {
        Ok(session) => session,
        Err(e) => panic!("{e}"),
    };
    let policy = SshFallbackPolicy::default();
    let report = probe_transport(&session, &policy, Duration::from_millis(100)).await;
    assert!(report.inconclusive);
    assert!(report.session_error.is_none());
    assert_eq!(report.transport, SshTransport::Unsupported);

    server.set_script(bare);
    let report = probe_transport(&session, &policy, LONG).await;
    assert!(!report.inconclusive, "not installed is a definite answer");

    server.set_script(|_| ExecReply::Close);
    let report = probe_transport(&session, &policy, LONG).await;
    assert!(!report.inconclusive);
    assert!(report.session_error.is_some());
}

/// A shim that works stays in use when a later probe pass times out.
#[tokio::test]
async fn inconclusive_reprobe_keeps_the_working_transport() {
    const CSV: &str = "0, GPU-0, Test GPU, 1, 42, 1, 2, 30, 1000, 100\n";
    fn shim(cmd: &str) -> ExecReply {
        match cmd {
            "all-smi --version" => ExecReply::Hang,
            "nvidia-smi --version" => ExecReply::Exit(0, "NVIDIA-SMI 1\n".to_string()),
            _ => ExecReply::Exit(0, CSV.to_string()),
        }
    }
    let server = TestSshServer::start(AuthMode::Accept, shim).await;
    let target = server.target();
    let identity = TestIdentity::new();
    let mut config = config(vec![target.clone()], &identity);
    config.fallback_policy = SshFallbackPolicy {
        try_nvidia_smi: true,
        try_rocm_smi: false,
    };
    let timing = SshTiming {
        probe_timeout: Duration::from_secs(2),
        reprobe_interval: Duration::from_millis(1),
        ..patient()
    };
    let strategy = SshStrategy::with_timing(config, timing);
    let f = Fixture { identity, strategy };
    assert_eq!(f.tick().await.gpu_info.len(), 1);
    assert_eq!(f.transport(&target), SshTransport::NvidiaSmi);

    server.set_script(|cmd| match cmd {
        "nvidia-smi --version" => ExecReply::Hang,
        other => shim(other),
    });
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert_eq!(f.tick().await.gpu_info.len(), 1);
    assert_eq!(f.transport(&target), SshTransport::NvidiaSmi);
}

#[tokio::test]
async fn closed_session_is_dropped() {
    let server = TestSshServer::start(AuthMode::Accept, bare).await;
    let target = server.target();
    let f = fixture(vec![target.clone()], patient());
    assert!(f.tick().await.connection_statuses[0].is_connected);
    // The server goes away, so the reconnect fails as well.
    drop(server);
    f.wait_for_close(&target).await;
    let data = f.tick().await;
    assert!(!data.connection_statuses[0].is_connected);
    assert_eq!(state(&data.connection_statuses[0]), "disconnected");
}

#[tokio::test]
async fn ssh_gpu_rows_are_capped() {
    let server = TestSshServer::start(AuthMode::Accept, healthy(300)).await;
    let f = fixture(vec![server.target()], patient());
    let data = f.tick().await;
    assert_eq!(data.gpu_info.len(), MAX_DEVICES_PER_TYPE);
    assert!(data.connection_statuses[0].is_connected);
}

#[tokio::test]
async fn device_cap_is_logged_once_per_session() {
    let server = TestSshServer::start(AuthMode::Accept, healthy(300)).await;
    let target = server.target();
    let id = target.host_id();
    let f = fixture(vec![target.clone()], patient());
    f.tick().await;
    let shared = &f.strategy.shared;
    assert!(!shared.first_truncation(&id), "the tick has logged it");

    // A new session starts over.
    server.close_connections();
    f.wait_for_close(&target).await;
    server.set_script(healthy(1));
    f.tick().await;
    assert!(shared.first_truncation(&id));
    assert!(!shared.first_truncation(&id));
}

/// The path the runner drives: `collect`, then `update_state`.
#[tokio::test]
async fn statuses_and_gpus_reach_the_app_state() {
    let good = TestSshServer::start(AuthMode::Accept, healthy(1)).await;
    let bad = TestSshServer::start(AuthMode::Reject, bare).await;
    let targets = vec![good.target(), bad.target(), good.target()];
    let f = fixture(targets, patient());
    assert_eq!(
        f.strategy.target_count(),
        2,
        "a repeated target counts once"
    );
    let app_state = Arc::new(Mutex::new(AppState::new()));
    let config = CollectionConfig::default();
    for _ in 0..2 {
        let data = match f.strategy.collect(&config).await {
            Ok(data) => data,
            Err(e) => panic!("{e}"),
        };
        f.strategy
            .update_state(Arc::clone(&app_state), data, &config)
            .await;
    }
    let app_state = app_state.lock().await;
    assert_eq!(app_state.gpu_info.len(), 1);
    assert_eq!(app_state.gpu_info[0].host_id, good.target().host_id());
    let status = &app_state.connection_status[&good.target().host_id()];
    assert_eq!(status.transport_chip.as_deref(), Some("native"));
    let status = &app_state.connection_status[&bad.target().host_id()];
    assert_eq!(state(status), "auth-failed");
    assert_eq!(app_state.tabs.len(), 5);
}

fn target(user: &str, host: &str, port: u16) -> SshTarget {
    SshTarget {
        user: user.to_string(),
        host: host.to_string(),
        port,
    }
}

#[test]
fn strategy_new_stores_targets_unchanged() {
    let cfg = SshStrategyConfig {
        targets: vec![target("a", "h1", 22), target("b", "h2", 2222)],
        explicit_key: None,
        strict_host_key: StrictHostKey::Yes,
        known_hosts: None,
        connect_timeout: Duration::from_secs(5),
        fallback_policy: SshFallbackPolicy::default(),
        concurrency: 16,
    };
    let strat = SshStrategy::new(cfg);
    assert_eq!(strat.target_count(), 2);
}

#[tokio::test]
async fn collect_empty_targets_errors() {
    let cfg = SshStrategyConfig {
        targets: Vec::new(),
        explicit_key: None,
        strict_host_key: StrictHostKey::Yes,
        known_hosts: None,
        connect_timeout: Duration::from_secs(5),
        fallback_policy: SshFallbackPolicy::default(),
        concurrency: 4,
    };
    let strat = SshStrategy::new(cfg);
    let result = strat.collect(&CollectionConfig::default()).await;
    match result {
        Err(CollectionError::Other(s)) => {
            assert!(s.contains("No SSH targets"));
        }
        Err(other) => panic!("expected Other err, got {other:?}"),
        Ok(_) => panic!("expected err, got Ok"),
    }
}
