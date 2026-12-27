// Copyright 2025 Lablup Inc.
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

use crate::device::common::tool_path::TPU_INFO;
use crate::device::readers::common_cache::MAX_DEVICES;
use crate::parsing::sanitize::sanitize_text;
use crate::utils::command::new_command;
use crate::utils::command_timeout::run_prepared_with_timeout;
use regex::Regex;
use std::collections::HashMap;
use std::io;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};
use std::thread;
use std::time::{Duration, Instant};
use tracing::debug;

static RUNNER: OnceLock<TpuInfoRunner> = OnceLock::new();
static ANSI_REGEX: OnceLock<Regex> = OnceLock::new();

/// CLI polling interval when gRPC is NOT available (fallback mode)
/// Set high to reduce overhead - CLI spawns a Python process each time
const POLL_INTERVAL_IDLE_SECS: u64 = 30;

/// CLI polling interval when gRPC IS available
/// This is rarely used since gRPC handles metrics directly
const POLL_INTERVAL_ACTIVE_SECS: u64 = 5;

/// Ceiling for one `tpu-info` run, which starts a Python interpreter.
const CLI_TIMEOUT: Duration = Duration::from_secs(10);

/// Metrics older than this are reported as missing. A failed poll is bridged;
/// values of a tool that stays broken disappear.
const STALE_AFTER: Duration = Duration::from_secs(3 * POLL_INTERVAL_IDLE_SECS);

/// Longest status message, the most a notification may have.
const MAX_STATUS_BYTES: usize = 200;

/// Start of the status when `tpu-info` ended with an error.
const EXITED_WITH_ERROR: &str = "tpu-info error";

/// Start of the status when `tpu-info` could not be started or timed out.
const COULD_NOT_RUN: &str = "Failed to run tpu-info";

/// Whether a status from [`TpuInfoRunner::get_status`] reports a failure, as
/// opposed to a run that is still to answer.
pub fn is_failure(status: &str) -> bool {
    status.starts_with(EXITED_WITH_ERROR) || status.starts_with(COULD_NOT_RUN)
}

/// Metric values by name, per device index.
type DeviceMetrics = HashMap<u32, HashMap<String, f64>>;

pub fn get_runner() -> &'static TpuInfoRunner {
    RUNNER.get_or_init(TpuInfoRunner::new)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum TableType {
    None,
    RuntimeUtilization,
    DutyCycle,
    HbmUsage,
    TensorCoreUtilization,
}

#[derive(Clone)]
pub struct TpuInfoRunner {
    /// What the last run that reported any value reported, and when. Replaced
    /// as a whole, so a device missing from a later run does not linger.
    latest: Arc<RwLock<Option<(Instant, DeviceMetrics)>>>,
    /// When a run last succeeded, with or without values.
    answered_at: Arc<RwLock<Option<Instant>>>,
    /// Status message for notification
    pub status: Arc<Mutex<String>>,
    /// Whether gRPC is currently available (set by tpu_grpc module)
    grpc_available: Arc<AtomicBool>,
}

impl Default for TpuInfoRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl TpuInfoRunner {
    pub fn new() -> Self {
        let runner = Self::idle();
        runner.start_background_thread();
        runner
    }

    /// A runner without its background thread.
    fn idle() -> Self {
        Self {
            latest: Arc::new(RwLock::new(None)),
            answered_at: Arc::new(RwLock::new(None)),
            status: Arc::new(Mutex::new("Initializing tpu-info...".to_string())),
            grpc_available: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Notify that gRPC is available (reduces CLI polling frequency)
    pub fn set_grpc_available(&self, available: bool) {
        self.grpc_available.store(available, Ordering::Relaxed);
    }

    fn start_background_thread(&self) {
        let runner = self.clone();

        thread::spawn(move || {
            // Run once immediately at startup
            runner.poll(Self::cli_command());

            loop {
                // Determine polling interval based on gRPC availability
                let poll_interval = if runner.grpc_available.load(Ordering::Relaxed) {
                    // gRPC is handling metrics - poll CLI less frequently
                    POLL_INTERVAL_ACTIVE_SECS
                } else {
                    // Fallback mode - still poll infrequently to reduce overhead
                    POLL_INTERVAL_IDLE_SECS
                };

                thread::sleep(Duration::from_secs(poll_interval));

                // Skip CLI execution if gRPC is available
                // (gRPC provides real-time metrics, CLI is just for fallback)
                if !runner.grpc_available.load(Ordering::Relaxed) {
                    runner.poll(Self::cli_command());
                }
            }
        });
    }

    /// Run tpu-info in normal mode (NOT streaming mode). Streaming mode uses
    /// Rich's Live display which doesn't work with pipes.
    fn cli_command() -> io::Result<Command> {
        let mut cmd = new_command(TPU_INFO.require()?);
        cmd.env("TERM", "dumb")
            .env("NO_COLOR", "1")
            .env("FORCE_COLOR", "0");
        Ok(cmd)
    }

    fn poll(&self, cmd: io::Result<Command>) {
        self.poll_within(cmd, CLI_TIMEOUT);
    }

    /// Run `cmd` for at most `timeout` and record what it reported.
    fn poll_within(&self, cmd: io::Result<Command>, timeout: Duration) {
        let result = cmd.and_then(|cmd| run_prepared_with_timeout(cmd, "tpu-info", timeout));
        self.record(result, Instant::now());
    }

    /// Take over the values of a run that ended at `now`. One that failed or
    /// reported none leaves the previous values to age out.
    fn record(&self, result: io::Result<Output>, now: Instant) {
        let status = match result {
            Ok(output) if output.status.success() => {
                *self
                    .answered_at
                    .write()
                    .unwrap_or_else(PoisonError::into_inner) = Some(now);
                let metrics = Self::parse_output(&String::from_utf8_lossy(&output.stdout));
                if !metrics.is_empty() {
                    let mut latest = self.latest.write().unwrap_or_else(PoisonError::into_inner);
                    *latest = Some((now, metrics));
                    "Ready".to_string()
                } else if self.has_fresh_metrics(now) {
                    return;
                } else {
                    "tpu-info running, no metrics yet...".to_string()
                }
            }
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                format!(
                    "{EXITED_WITH_ERROR}: {}",
                    stderr.lines().next().unwrap_or("unknown error")
                )
            }
            Err(e) => format!("{COULD_NOT_RUN}: {e}"),
        };
        // The tool's own text goes to the terminal, and a longer message would
        // be refused by the notification bar.
        let status = sanitize_text(&status, MAX_STATUS_BYTES).into_owned();
        *self.status.lock().unwrap_or_else(PoisonError::into_inner) = status;
    }

    fn has_fresh_metrics(&self, now: Instant) -> bool {
        let latest = self.latest.read().unwrap_or_else(PoisonError::into_inner);
        latest.as_ref().is_some_and(|(at, _)| is_fresh(*at, now))
    }

    /// Every value in the output of one run.
    fn parse_output(stdout: &str) -> DeviceMetrics {
        let mut metrics = DeviceMetrics::new();
        let mut current_table = TableType::None;
        for line in stdout.lines() {
            Self::parse_line(line, &mut current_table, &mut metrics);
        }
        metrics
    }

    fn parse_line(line: &str, current_table: &mut TableType, metrics: &mut DeviceMetrics) {
        let ansi_regex = ANSI_REGEX.get_or_init(|| {
            Regex::new(
                r"[\u001b\u009b][\[()#;?]*(?:[0-9]{1,4}(?:;[0-9]{0,4})*)?[0-9A-ORZcf-nqry=><]",
            )
            .unwrap()
        });
        let line_no_ansi = ansi_regex.replace_all(line, "");
        let line = line_no_ansi.trim();

        if line.is_empty() {
            return;
        }

        // 1. Detect table headers
        if line.contains("TPU Runtime Utilization") {
            *current_table = TableType::RuntimeUtilization;
            return;
        } else if line.contains("TPU Duty Cycle") {
            *current_table = TableType::DutyCycle;
            return;
        } else if line.contains("TPU HBM Usage") {
            *current_table = TableType::HbmUsage;
            return;
        } else if line.contains("TensorCore Utilization") {
            *current_table = TableType::TensorCoreUtilization;
            return;
        } else if line.contains("Runtime Utilization Status")
            || line.contains("Supported Metrics")
            || line.contains("TPU Chips")
            || line.contains("TPU Process Info")
        {
            *current_table = TableType::None; // Skip other tables/warnings
            return;
        }

        // 2. Parse table rows
        if line.contains('│') || line.contains('┃') || line.contains('|') {
            let normalized_line = line.replace(['│', '┃'], "|");
            let parts: Vec<&str> = normalized_line
                .split('|')
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .collect();

            match *current_table {
                TableType::RuntimeUtilization => {
                    // Header: ["Chip", "HBM Usage (GiB)", "Duty cycle"]
                    // Row: "0", "1.23 GiB / 16.00 GiB", "45.67%" (or "N/A")
                    if parts.len() >= 3
                        && let Some(idx) = parse_device_index(parts[0])
                    {
                        let hbm_str = parts[1];
                        let duty_str = parts[2];

                        if hbm_str != "N/A" {
                            let (used, total) = Self::parse_hbm_usage(hbm_str);
                            let dev_map = metrics.entry(idx).or_default();
                            dev_map.insert("hbm_usage".to_string(), used);
                            dev_map.insert("memory_total".to_string(), total);
                            debug!("Parsed RuntimeUtil HBM [Dev {}]: {} / {}", idx, used, total);
                        }

                        if duty_str != "N/A" && !duty_str.is_empty() {
                            let duty = Self::parse_percent(duty_str);
                            let dev_map = metrics.entry(idx).or_default();
                            dev_map.insert("duty_cycle_percent".to_string(), duty);
                            debug!("Parsed RuntimeUtil Duty [Dev {}]: {}", idx, duty);
                        }
                    }
                }
                TableType::DutyCycle => {
                    // Header: ["Core ID", "Duty Cycle (%)"]
                    // Row: "0", "N/A" or "10.5%"
                    if parts.len() >= 2
                        && let Some(idx) = parse_device_index(parts[0])
                    {
                        let val_str = parts[1];
                        if val_str != "N/A" {
                            let val = Self::parse_percent(val_str);
                            let dev_map = metrics.entry(idx).or_default();
                            dev_map.insert("duty_cycle_percent".to_string(), val);
                            debug!("Parsed DutyCycle [Dev {}]: {}", idx, val);
                        }
                    }
                }
                TableType::HbmUsage => {
                    // Header: ["Device", "HBM Usage (GiB)"]
                    // Row: "0", "N/A" or "1.23 GiB / 16.00 GiB"
                    if parts.len() >= 2
                        && let Some(idx) = parse_device_index(parts[0])
                    {
                        let val_str = parts[1];
                        if val_str != "N/A" {
                            let (used, total) = Self::parse_hbm_usage(val_str);
                            let dev_map = metrics.entry(idx).or_default();
                            dev_map.insert("hbm_usage".to_string(), used);
                            dev_map.insert("memory_total".to_string(), total);
                            debug!("Parsed HBM [Dev {}]: {} / {}", idx, used, total);
                        }
                    }
                }
                TableType::TensorCoreUtilization => {
                    // Header: ["Core ID", "TensorCore Utilization"]
                    // Row: "0", "0.00%"
                    if parts.len() >= 2
                        && let Some(idx) = parse_device_index(parts[0])
                    {
                        let val_str = parts[1];
                        if val_str != "N/A" {
                            let util = Self::parse_percent(val_str);
                            let dev_map = metrics.entry(idx).or_default();
                            dev_map.insert("tensorcore_utilization".to_string(), util);
                            debug!("Parsed TensorCore [Dev {}]: {}", idx, util);
                        }
                    }
                }
                TableType::None => {}
            }
        }
    }

    fn parse_hbm_usage(s: &str) -> (f64, f64) {
        // "1.23 GiB / 16.00 GiB"
        let parts: Vec<&str> = s.split('/').map(|p| p.trim()).collect();
        if parts.len() >= 2 {
            (Self::parse_bytes(parts[0]), Self::parse_bytes(parts[1]))
        } else {
            (0.0, 0.0)
        }
    }

    fn parse_bytes(s: &str) -> f64 {
        let parts: Vec<&str> = s.split_whitespace().collect();
        if parts.is_empty() {
            return 0.0;
        }
        if let Ok(mut val) = parts[0].parse::<f64>() {
            if parts.len() >= 2 {
                let unit = parts[1].to_lowercase();
                if unit.contains("gi") || unit == "gb" {
                    val *= 1024.0 * 1024.0 * 1024.0;
                } else if unit.contains("mi") || unit == "mb" {
                    val *= 1024.0 * 1024.0;
                } else if unit.contains("ki") || unit == "kb" {
                    val *= 1024.0;
                }
            }
            val
        } else {
            0.0
        }
    }

    fn parse_percent(s: &str) -> f64 {
        // "45.67%" or "N/A"
        s.trim_end_matches('%').parse::<f64>().unwrap_or(0.0)
    }

    pub fn get_status(&self) -> Option<String> {
        let s = self
            .status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        // With the gRPC server answering, the tool is not needed, and a failure
        // of its one run at startup would stay the status.
        let irrelevant = is_failure(&s) && self.grpc_available.load(Ordering::Relaxed);
        if s == "Ready" || irrelevant {
            None
        } else {
            Some(s)
        }
    }

    /// Whether `tpu-info` has answered lately. A device without values is idle
    /// if so, and unknown otherwise.
    pub fn is_answering(&self) -> bool {
        self.is_answering_at(Instant::now())
    }

    fn is_answering_at(&self, now: Instant) -> bool {
        self.answered_at
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some_and(|at| is_fresh(at, now))
    }

    /// The last reported value of `key`, unless it is stale.
    pub fn get_metric(&self, device_idx: u32, key: &str) -> Option<f64> {
        self.get_metric_at(device_idx, key, Instant::now())
    }

    fn get_metric_at(&self, device_idx: u32, key: &str, now: Instant) -> Option<f64> {
        let latest = self.latest.read().unwrap_or_else(PoisonError::into_inner);
        let (_, metrics) = latest.as_ref().filter(|(at, _)| is_fresh(*at, now))?;
        metrics.get(&device_idx)?.get(key).copied()
    }
}

fn parse_device_index(s: &str) -> Option<u32> {
    s.parse()
        .ok()
        .filter(|&index: &u32| (index as usize) < MAX_DEVICES)
}

fn is_fresh(at: Instant, now: Instant) -> bool {
    now.saturating_duration_since(at) <= STALE_AFTER
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    fn exited(code: i32, stdout: &str) -> io::Result<Output> {
        Ok(Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: b"no TPU found".to_vec(),
        })
    }

    /// A `TPU Duty Cycle` table with one row per `(device, percent)`.
    fn duty_table(rows: &[(u32, f64)]) -> String {
        let mut text = "TPU Duty Cycle\n┃ Core ID ┃ Duty Cycle (%) ┃\n".to_string();
        for (device, percent) in rows {
            text.push_str(&format!("│ {device} │ {percent}% │\n"));
        }
        text
    }

    const KEY: &str = "duty_cycle_percent";

    #[test]
    fn a_device_missing_from_the_next_run_is_gone() {
        let runner = TpuInfoRunner::idle();
        let now = Instant::now();
        runner.record(exited(0, &duty_table(&[(0, 10.0), (1, 20.0)])), now);
        assert_eq!(runner.get_metric_at(1, KEY, now), Some(20.0));
        assert_eq!(runner.get_status(), None);

        runner.record(exited(0, &duty_table(&[(0, 30.0)])), now);
        assert_eq!(runner.get_metric_at(0, KEY, now), Some(30.0));
        assert_eq!(runner.get_metric_at(1, KEY, now), None);
    }

    #[test]
    fn values_age_out_when_runs_fail_and_come_back() {
        let runner = TpuInfoRunner::idle();
        let t0 = Instant::now();
        runner.record(exited(0, &duty_table(&[(0, 10.0)])), t0);

        // A timeout, an error status and a run without values keep the last
        // values, but do not make them younger.
        let failures = [
            Err(io::ErrorKind::TimedOut.into()),
            exited(1, &duty_table(&[(0, 99.0)])),
            exited(0, "TPU Duty Cycle\n│ 0 │ N/A │\n"),
        ];
        for (seconds, failure) in [30, 60, 90].into_iter().zip(failures) {
            let now = t0 + Duration::from_secs(seconds);
            runner.record(failure, now);
            assert_eq!(runner.get_metric_at(0, KEY, now), Some(10.0));
        }
        let late = t0 + Duration::from_secs(91);
        assert_eq!(runner.get_metric_at(0, KEY, late), None);

        runner.record(exited(0, &duty_table(&[(0, 40.0)])), late);
        assert_eq!(runner.get_metric_at(0, KEY, late), Some(40.0));
        assert_eq!(runner.get_status(), None);
    }

    #[test]
    fn only_a_failed_run_is_a_failure() {
        let runner = TpuInfoRunner::idle();
        assert!(!is_failure(&runner.get_status().unwrap()));
        runner.record(Err(io::Error::other("no such tool")), Instant::now());
        let status = runner.get_status().unwrap();
        assert!(is_failure(&status), "{status}");
        // Not worth a message while gRPC provides the values.
        runner.set_grpc_available(true);
        assert_eq!(runner.get_status(), None);
        assert!(is_failure("tpu-info error: Initializing backend"));
        assert!(!is_failure("tpu-info running, no metrics yet..."));
    }

    #[test]
    fn the_status_is_one_clean_line_that_fits_a_notification() {
        let runner = TpuInfoRunner::idle();
        let mut output = exited(1, "").unwrap();
        output.stderr = format!("bad\u{7}\t{}\nmore", "x".repeat(1000)).into_bytes();
        runner.record(Ok(output), Instant::now());
        let status = runner.get_status().unwrap();
        assert!(status.starts_with("tpu-info error: bad xxx"), "{status}");
        assert_eq!(status.len(), 200);
    }

    #[test]
    fn impossible_device_indices_are_ignored() {
        let output = duty_table(&[(0, 1.0), (255, 2.0), (256, 3.0), (4_000_000_000, 4.0)]);
        let mut indices: Vec<u32> = TpuInfoRunner::parse_output(&output).into_keys().collect();
        indices.sort_unstable();
        assert_eq!(indices, [0, 255]);
    }

    #[test]
    fn a_hanging_tpu_info_is_given_up() {
        let runner = TpuInfoRunner::idle();
        let mut cmd = new_command("/bin/sh");
        cmd.args(["-c", "/bin/sleep 30"]);
        let started = Instant::now();
        runner.poll_within(Ok(cmd), Duration::from_millis(200));
        assert!(started.elapsed() < Duration::from_secs(5));
        let status = runner.get_status().unwrap();
        assert!(status.contains("timed out"), "{status}");
    }

    #[test]
    fn a_run_without_values_is_an_answer_and_a_failed_one_is_not() {
        let runner = TpuInfoRunner::idle();
        let t0 = Instant::now();
        assert!(!runner.is_answering_at(t0));
        runner.record(exited(1, ""), t0);
        assert!(!runner.is_answering_at(t0));
        runner.record(exited(0, "TPU Duty Cycle\n│ 0 │ N/A │\n"), t0);
        assert!(runner.is_answering_at(t0 + STALE_AFTER));
        runner.record(Err(io::ErrorKind::TimedOut.into()), t0 + STALE_AFTER);
        assert!(!runner.is_answering_at(t0 + STALE_AFTER + Duration::from_secs(1)));
    }

    #[test]
    fn a_poisoned_lock_is_not_fatal() {
        let runner = TpuInfoRunner::idle();
        let poisoner = runner.clone();
        let _ = thread::spawn(move || {
            let _latest = poisoner.latest.write().unwrap();
            let _status = poisoner.status.lock().unwrap();
            panic!("poison both locks");
        })
        .join();
        assert!(runner.latest.is_poisoned() && runner.status.is_poisoned());

        let now = Instant::now();
        runner.record(exited(0, &duty_table(&[(0, 10.0)])), now);
        assert_eq!(runner.get_metric(0, KEY), Some(10.0));
        assert_eq!(runner.get_status(), None);
    }
}
