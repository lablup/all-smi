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

//! The task that collects from one SSH host (issue #194): connect, probe for
//! a transport, run its command, parse the output, and leave the result in
//! the shared state of `ssh_host`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::ssh_host::{BusyGuard, HostSample, ProbeReport, SshShared, connecting_status};
use crate::app_state::ConnectionStatus;
use crate::device::GpuInfo;
use crate::metrics::energy::MAX_POWER_WATTS;
use crate::network::nvidia_smi_shim::{NVIDIA_SMI_COMMAND, parse_nvidia_smi_csv};
use crate::network::rocm_smi_shim::{ROCM_SMI_COMMAND, parse_rocm_smi_json};
use crate::network::ssh_client::{
    ConnectParams, DEFAULT_INACTIVITY, ExecOutput, SshClientError, SshSession,
};
use crate::network::ssh_decision::{
    MIN_NATIVE_VERSION, ProbeOutcomes, ProbeResult, native_supported, select_transport,
};
use crate::network::ssh_target::SshTarget;
use crate::network::ssh_transport::{SshFallbackPolicy, SshTransport};
use crate::parsing::sanitize::{MAX_DEVICES_PER_TYPE, sanitize_gpu, sanitize_rows};
use crate::snapshot::options::Snapshot;

const NATIVE_SNAPSHOT_CMD: &str = "all-smi snapshot --format json --include gpu,cpu,memory,chassis";
const NATIVE_VERSION_CMD: &str = "all-smi --version";

/// Collect once from the host of `guard` and publish the result as its
/// latest sample.
pub(super) async fn run_host_task(guard: BusyGuard) {
    let Some((gpus, status)) = collect_one_host(&guard.shared, &guard.target).await else {
        return;
    };
    guard.shared.with_host(&guard.target.host_id(), |host| {
        host.latest = Some(HostSample {
            gpus,
            status,
            at: Instant::now(),
        });
    });
}

/// `None` when the strategy was dropped before the host got its turn.
async fn collect_one_host(
    shared: &SshShared,
    target: &SshTarget,
) -> Option<(Vec<GpuInfo>, ConnectionStatus)> {
    let host_id = target.host_id();
    let failed = |e: &SshClientError| Some((Vec::new(), shared.session_failed(target, e)));

    let (cached, lost) = shared.with_host(&host_id, |host| {
        let mut lost = false;
        if host.session_closed() {
            host.session = None;
            host.latest = None;
            // A host that delivered data is reconnected at once, also when it
            // closes the connection after every command: backing off would
            // hide data that it does deliver. One that never did is failing.
            lost = !host.delivered;
        }
        let probe_due = host.next_probe_at.is_some_and(|at| at <= Instant::now());
        let cached = host.session.clone().map(|session| (session, probe_due));
        (cached, lost)
    })?;
    if lost {
        return failed(&SshClientError::Protocol(
            "the server closed the connection".to_string(),
        ));
    }

    let survived = cached.is_some();
    let session = match cached {
        Some((session, false)) => session,
        Some((session, true)) => {
            let report = probe_transport(
                &session,
                &shared.config.fallback_policy,
                shared.timing.probe_timeout,
            )
            .await;
            if let Some(e) = &report.session_error {
                return failed(e);
            }
            shared.store_probe(&host_id, &report, None);
            session
        }
        None => {
            let _permit = shared.semaphore.acquire().await.ok()?;
            let params = ConnectParams {
                target: target.clone(),
                explicit_key: shared.config.explicit_key.clone(),
                connect_timeout: shared.config.connect_timeout,
                inactivity: DEFAULT_INACTIVITY,
            };
            let session = match SshSession::connect(params, Arc::clone(&shared.verifier)).await {
                Ok(session) => session,
                Err(e) => return failed(&e),
            };
            let report = probe_transport(
                &session,
                &shared.config.fallback_policy,
                shared.timing.probe_timeout,
            )
            .await;
            if let Some(e) = &report.session_error {
                return failed(e);
            }
            shared.store_probe(&host_id, &report, Some(&session));
            session
        }
    };

    Some(exec_and_parse(shared, target, &session, survived).await)
}

/// Run `all-smi --version` + optional shim `--version` probes over the
/// already-open SSH session and pick the best transport per the
/// decision tree.
pub(super) async fn probe_transport(
    session: &SshSession,
    policy: &SshFallbackPolicy,
    timeout: Duration,
) -> ProbeReport {
    let mut outcomes = ProbeOutcomes::default();
    let mut report = ProbeReport {
        transport: SshTransport::Unsupported,
        inconclusive: false,
        session_error: None,
    };

    outcomes.native = probe(session, NATIVE_VERSION_CMD, timeout, &mut report, |out| {
        let supported = native_supported(out.stdout.lines().next().unwrap_or(""));
        if !supported {
            tracing::info!(
                min_major = MIN_NATIVE_VERSION.0,
                min_minor = MIN_NATIVE_VERSION.1,
                "remote all-smi version too old; falling back to shim"
            );
        }
        supported
    })
    .await;

    let has_output = |out: &ExecOutput| !out.stdout.trim().is_empty();
    // Each probe runs only if no better transport was found, so a hanging
    // tool that would not be used cannot make the report inconclusive.
    if policy.try_nvidia_smi && outcomes.native != ProbeResult::Available {
        outcomes.nvidia_smi = probe(
            session,
            "nvidia-smi --version",
            timeout,
            &mut report,
            has_output,
        )
        .await;
    }
    if policy.try_rocm_smi
        && outcomes.native != ProbeResult::Available
        && outcomes.nvidia_smi != ProbeResult::Available
    {
        outcomes.rocm_smi = probe(
            session,
            "rocm-smi --version",
            timeout,
            &mut report,
            has_output,
        )
        .await;
    }

    report.transport = select_transport(&outcomes, policy);
    report
}

async fn probe(
    session: &SshSession,
    cmd: &str,
    timeout: Duration,
    report: &mut ProbeReport,
    usable: impl Fn(&ExecOutput) -> bool,
) -> ProbeResult {
    if report.session_error.is_some() {
        return ProbeResult::NotAttempted;
    }
    match session.exec_with_timeout(cmd, timeout).await {
        Ok(out) if out.is_success() && usable(&out) => return ProbeResult::Available,
        Ok(_) => {}
        Err(SshClientError::ExecTimeout(_)) => report.inconclusive = true,
        Err(e) => report.session_error = Some(e),
    }
    ProbeResult::NotAvailable
}

/// `survived` tells that the session is from an earlier tick. Until then only
/// delivered data shows that it works: the server may be about to close it.
async fn exec_and_parse(
    shared: &SshShared,
    target: &SshTarget,
    session: &SshSession,
    survived: bool,
) -> (Vec<GpuInfo>, ConnectionStatus) {
    let host_id = target.host_id();
    let (transport, probe_inconclusive) = shared
        .with_host(&host_id, |h| (h.transport, h.probe_inconclusive))
        .unwrap_or((SshTransport::Unsupported, false));
    let mut status = connecting_status(target);
    status.transport_chip = Some(transport.chip_label().to_string());
    let timestamp = jiff::Timestamp::now()
        .strftime("%Y-%m-%dT%H:%M:%SZ")
        .to_string();

    let cmd = match transport {
        SshTransport::Native => NATIVE_SNAPSHOT_CMD,
        SshTransport::NvidiaSmi => NVIDIA_SMI_COMMAND,
        SshTransport::RocmSmi => ROCM_SMI_COMMAND,
        SshTransport::Unsupported => {
            if probe_inconclusive {
                // Nothing is known about the host, not even that it works.
                status.mark_failure(
                    "timeout: a version probe did not finish, will probe again".into(),
                );
                return (Vec::new(), status);
            }
            if survived {
                shared.session_answered(&host_id);
            }
            status.mark_success();
            status.last_error = Some("unsupported: no all-smi, nvidia-smi, or rocm-smi".into());
            return (Vec::new(), status);
        }
    };

    let output = match session.exec(cmd).await {
        Ok(o) => o,
        Err(e) => {
            // This drops the cached session, so the next attempt reconnects
            // rather than keep poking at a dead socket.
            let mut failure = shared.session_failed(target, &e);
            failure.transport_chip = status.transport_chip;
            return (Vec::new(), failure);
        }
    };
    if output.is_success() {
        shared.with_host(&host_id, |host| host.delivered = true);
    }
    if output.is_success() || survived {
        shared.session_answered(&host_id);
    }

    if !output.is_success() {
        // A non-zero exit is most often a local issue (missing binary,
        // wrong sudo, etc.) — do NOT invalidate the session for that.
        status.mark_failure(format!(
            "exit {:?}: {}",
            output.exit_status,
            truncate(&output.stderr, 240)
        ));
        return (Vec::new(), status);
    }

    let hostname = target.hostname();
    let log_truncation = |reported| {
        // Once per session, not on every tick.
        if shared.first_truncation(&host_id) {
            tracing::warn!(
                host = %hostname,
                reported,
                cap = MAX_DEVICES_PER_TYPE,
                "remote host reported too many devices, truncating"
            );
        }
    };
    match parse_output(
        transport,
        &output,
        &host_id,
        hostname,
        &timestamp,
        log_truncation,
    ) {
        Ok(gpus) => {
            status.mark_success();
            (gpus, status)
        }
        Err(e) => {
            status.mark_failure(e);
            (Vec::new(), status)
        }
    }
}

/// Turn the output of one remote command into device rows that are bounded and
/// safe to display, whichever transport produced it. `on_truncation` gets the
/// reported number of devices when it is over the limit.
fn parse_output(
    transport: SshTransport,
    output: &ExecOutput,
    host_id: &str,
    hostname: &str,
    timestamp: &str,
    on_truncation: impl FnOnce(usize),
) -> Result<Vec<GpuInfo>, String> {
    let mut gpus = match transport {
        SshTransport::Native => parse_native_snapshot(output, host_id, hostname, timestamp),
        SshTransport::NvidiaSmi => {
            parse_nvidia_smi_csv(&output.stdout, host_id, hostname, timestamp).map_err(|e| {
                tracing::warn!(host = %hostname, error = %e, "nvidia-smi parse failure");
                format!("nvidia-smi parse: {e}")
            })
        }
        SshTransport::RocmSmi => parse_rocm_smi_json(&output.stdout, host_id, hostname, timestamp)
            .map_err(|e| {
                tracing::warn!(host = %hostname, error = %e, "rocm-smi parse failure");
                format!("rocm-smi parse: {e}")
            }),
        SshTransport::Unsupported => Ok(Vec::new()),
    }?;

    if gpus.len() > MAX_DEVICES_PER_TYPE {
        on_truncation(gpus.len());
    }
    sanitize_rows(&mut gpus, MAX_DEVICES_PER_TYPE, sanitize_gpu);
    gpus.iter_mut().for_each(bound_readings);
    Ok(gpus)
}

/// Bound the readings of a row to their physical range, as the HTTP parser
/// does. A negative reading means "not available" and is kept.
fn bound_readings(gpu: &mut GpuInfo) {
    gpu.utilization = gpu.utilization.min(100.0);
    gpu.power_consumption = gpu.power_consumption.min(MAX_POWER_WATTS);
}

/// Parse the native `all-smi snapshot --format json` output. The
/// snapshot sets hostnames / host_ids per the remote machine, but we
/// re-label them to the SSH host identifier so the tab routing stays
/// consistent.
fn parse_native_snapshot(
    output: &ExecOutput,
    host_id: &str,
    hostname: &str,
    timestamp: &str,
) -> Result<Vec<GpuInfo>, String> {
    let snap: Snapshot =
        serde_json::from_str(&output.stdout).map_err(|e| format!("native snapshot JSON: {e}"))?;
    let mut gpus = snap.gpus.unwrap_or_default();
    for gpu in &mut gpus {
        gpu.host_id = host_id.to_string();
        gpu.hostname = hostname.to_string();
        gpu.time = timestamp.to_string();
        gpu.detail
            .insert("transport".to_string(), "ssh/native".to_string());
    }
    Ok(gpus)
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    // Slice on a char boundary so multi-byte stderr (e.g. remotes that
    // emit non-ASCII error messages) cannot panic the view loop.
    let mut end = 0;
    for (idx, _) in s.char_indices() {
        if idx > max {
            break;
        }
        end = idx;
    }
    let mut out = s[..end].to_string();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_shortens_long_strings() {
        let long = "x".repeat(500);
        let out = truncate(&long, 10);
        assert!(out.len() <= 20);
        assert!(out.ends_with('…'));
    }

    #[test]
    fn truncate_preserves_short_strings() {
        assert_eq!(truncate("abc", 10), "abc");
    }

    #[test]
    fn truncate_does_not_panic_on_multibyte_boundary() {
        // Each `é` is two bytes in UTF-8.  Requesting a cut at a
        // byte index that lands in the middle of a character used to
        // panic; the fix walks `char_indices` so the cut always lands
        // on a valid boundary.
        let s = "éééééééé";
        let out = truncate(s, 3);
        assert!(out.ends_with('…'));
        // Make sure the truncated portion is valid UTF-8.
        assert!(out.is_char_boundary(out.len()));
    }
}

/// Remote output is bounded and stripped of terminal controls (issue #564).
#[cfg(test)]
mod untrusted_output {
    use super::*;
    use crate::parsing::sanitize::is_terminal_unsafe;
    use crate::snapshot::options::sanitize_tests::{TAINT, tainted_snapshot_json};

    const ROWS: usize = MAX_DEVICES_PER_TYPE + 1;

    fn check(transport: SshTransport, stdout: String) {
        let output = ExecOutput {
            stdout,
            stderr: String::new(),
            exit_status: Some(0),
        };
        let gpus = parse_output(transport, &output, "u@h:22", "h", "t", |_| {}).unwrap();
        assert_eq!(gpus.len(), MAX_DEVICES_PER_TYPE);
        for gpu in gpus {
            assert_eq!(gpu.utilization, 100.0);
            assert_eq!(gpu.power_consumption, MAX_POWER_WATTS);
            assert!(!gpu.detail.is_empty());
            for s in [&gpu.name, &gpu.uuid, &gpu.instance]
                .into_iter()
                .chain(gpu.detail.keys())
                .chain(gpu.detail.values())
            {
                assert!(!s.chars().any(is_terminal_unsafe), "{s:?}");
            }
        }
    }

    #[test]
    fn native_snapshot() {
        let mut json = tainted_snapshot_json();
        json["gpus"][0]["utilization"] = 1e300.into();
        json["gpus"][0]["power_consumption"] = 1e300.into();
        let gpu = json["gpus"][0].clone();
        json["gpus"] = vec![gpu; ROWS].into();
        check(SshTransport::Native, json.to_string());
    }

    #[test]
    fn nvidia_smi() {
        // The CSV is split into lines first, so a field cannot hold a break.
        let csv: String = (0..ROWS)
            .map(|i| {
                format!("{i}, GPU\u{1b}-{i}, N\u{7}1, 1\u{1b}.0, 1000000, 1, 1, 1, 1, 1000000\n")
            })
            .collect();
        check(SshTransport::NvidiaSmi, csv);
    }

    #[test]
    fn rocm_smi() {
        let mut json = serde_json::json!({"system": {"Driver version": format!("6{TAINT}")}});
        for i in 0..ROWS {
            json[format!("card{i}")] = serde_json::json!({
                "Card series": format!("Card{TAINT}"),
                "Unique ID": format!("0x{i}{TAINT}"),
                "GPU use (%)": "1000000",
                "Average Graphics Package Power (W)": "1000000",
            });
        }
        check(SshTransport::RocmSmi, json.to_string());
    }
}
