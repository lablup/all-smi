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

//! Metric recording (`all-smi record`) and replay (`view --replay`).
//!
//! The record side captures one NDJSON frame per collection cycle using
//! the same serializer as the `snapshot` subcommand, plus an optional
//! header frame and sparse index frames every 1000 data frames.
//!
//! The replay side ([`Replayer`](crate::record::replay::Replayer)) streams those frames back so the
//! `view` TUI can reconstruct the exact `RenderSnapshot` the operator
//! would have seen live. Compression (`.zst`, `.gz`) is auto-detected from
//! the file extension.
//!
//! See issue #187 for the motivation and user-facing contract.

pub mod replay;
pub mod writer;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::json;

use crate::cli::{RecordArgs, RecordCompression, RecordSource, SnapshotIncludes};
use crate::common::config_file::RecordSettings;
use crate::common::secure_write::create_trusted_dir;
use crate::snapshot::serializers::write_frame_json;
use crate::snapshot::{
    DefaultSnapshotCollector, SNAPSHOT_SCHEMA_VERSION, SectionGate, Snapshot, SnapshotCollector,
    SnapshotOptions, collect_once_gated,
};

use writer::{Codec, RotatingWriter};

/// How many data frames between sparse index checkpoints. Match the
/// issue spec's value exactly — downstream consumers (e.g., external
/// tools that parse the NDJSON stream) rely on this spacing when they
/// walk index frames.
const INDEX_EVERY_N_FRAMES: u64 = 1000;

/// Default basename used for the recorder's NDJSON stream when the
/// operator does not pass `-o`. Defined once here so the CLI layer,
/// resolver, doc comments, and tests stay aligned (see issue #223).
pub const DEFAULT_BASENAME: &str = "all-smi-record.ndjson.zst";

/// Resolved, validated options for a recording run.
pub struct RecorderOptions {
    pub output: PathBuf,
    /// `output` is in the default directory below the cache directory, not
    /// one that the operator named.
    pub default_output_dir: bool,
    pub interval: Duration,
    pub duration: Option<Duration>,
    pub source: RecordSource,
    pub hosts: Vec<String>,
    pub hostfile: Option<String>,
    pub includes: SnapshotIncludes,
    pub max_size: u64,
    pub max_files: u32,
    pub codec: Codec,
}

impl RecorderOptions {
    /// Convert parsed CLI args into orchestrator options. All human-facing
    /// errors are raised here so the `record` subcommand fails fast before
    /// opening any files. Thin wrapper over
    /// [`Self::from_args_with_settings`] with no config layer, for tests.
    #[cfg(test)]
    pub fn from_args(args: &RecordArgs) -> Result<Self> {
        Self::from_args_with_settings(args, None)
    }

    /// Merged CLI + `[record]` config constructor. Precedence
    /// (highest → lowest):
    ///
    /// * Explicit CLI flag (`-o <path>` / `--compress`) — always
    ///   honored verbatim, including when the path happens to equal
    ///   [`DEFAULT_BASENAME`].
    /// * Config file (`record.output_dir`, `record.compress`) —
    ///   tilde-expanded so `output_dir = "~/my-records"` resolves to
    ///   the user's home at record time.
    /// * Platform cache helper ([`crate::common::paths::cache_dir`]
    ///   joined with `"records"`) — on Linux this resolves to
    ///   `$XDG_CACHE_HOME/all-smi/records` (or `~/.cache/all-smi/records`
    ///   when `$XDG_CACHE_HOME` is unset), on macOS to
    ///   `~/Library/Caches/all-smi/records`, on Windows to
    ///   `%LOCALAPPDATA%\all-smi\records`. Issue #229.
    /// * Final fallback: [`DEFAULT_BASENAME`] in the current working
    ///   directory (when no home-like directory is available — bare
    ///   CI shells, containers without `$HOME`).
    ///
    /// The CLI binary passes `Settings::default().record` when no
    /// config file exists; its empty `output_dir` intentionally
    /// delegates to the same platform cache tier, keeping `record
    /// --help`, README text, and resolver behavior aligned.
    pub fn from_args_with_settings(
        args: &RecordArgs,
        settings: Option<&RecordSettings>,
    ) -> Result<Self> {
        let includes = args
            .includes()
            .map_err(|msg| anyhow!("invalid --include: {msg}"))?;
        if includes.is_empty() {
            bail!("at least one section must be requested via --include");
        }

        let duration = parse_duration(&args.duration).context("invalid --duration")?;
        let max_size = parse_byte_size(&args.max_size).context("invalid --max-size")?;
        if args.max_files == 0 {
            bail!("--max-files must be >= 1");
        }

        let raw_hosts: Vec<String> = args.hosts.clone().unwrap_or_default();
        let hosts = if args.source == RecordSource::Remote {
            crate::common::http_hosts::normalize_http_hosts(&raw_hosts)?
        } else {
            raw_hosts
        };
        if args.source == RecordSource::Remote && hosts.is_empty() && args.hostfile.is_none() {
            bail!("--source=remote requires --hosts or --hostfile");
        }

        // `--compress` wins when set; otherwise the `[record]` config
        // chooses the codec. Without this the `record.compress` key
        // was documented but silently ignored — detection fell through
        // to the file extension.
        let compress_override: Option<RecordCompression> = args.compress.or_else(|| {
            settings.map(|s| s.compress.as_str()).and_then(|c| match c {
                "zstd" => Some(RecordCompression::Zstd),
                "gzip" => Some(RecordCompression::Gzip),
                "none" => Some(RecordCompression::None),
                _ => None, // apply_file_record already validated this
            })
        });

        // Resolve the output path. Precedence: explicit `-o` >
        // `record.output_dir` config (`expand_tilde`) > platform cache
        // dir from `paths::cache_dir()` joined with `records/` >
        // `DEFAULT_BASENAME` in the current working directory.
        //
        // Issue #229: the third tier replaced the previous hard-coded
        // `~/.cache/all-smi/records` literal so the layout is correct
        // on macOS (`~/Library/Caches/...`) and Windows
        // (`%LOCALAPPDATA%\...`) too.
        let mut default_output_dir = false;
        let output = match &args.output {
            Some(p) => p.clone(),
            None => {
                let configured = settings
                    .and_then(|s| s.output_dir.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let base = match configured {
                    Some(d) => Some(crate::common::paths::expand_tilde(std::path::Path::new(d))),
                    None => crate::common::paths::cache_dir().map(|d| d.join("records")),
                };
                match base {
                    Some(b) => {
                        default_output_dir = configured.is_none();
                        b.join(DEFAULT_BASENAME)
                    }
                    None => std::path::PathBuf::from(DEFAULT_BASENAME),
                }
            }
        };

        let codec = Codec::detect(&output, compress_override);
        // Sanity-check extension / codec combinations. We accept
        // mismatches (operator override wins) but warn so the file does
        // not end up unreadable-by-default.
        if compress_override.is_some()
            && let Some(warn) = codec_extension_mismatch(&output, compress_override)
        {
            eprintln!("warning: {warn}");
        }

        Ok(Self {
            output,
            default_output_dir,
            interval: Duration::from_secs(args.interval.max(1)),
            duration,
            source: args.source,
            hosts,
            hostfile: args.hostfile.clone(),
            includes,
            max_size,
            max_files: args.max_files,
            codec,
        })
    }
}

/// Shortest interval the recorder ticks at. The CLI path already clamps
/// `--interval` to whole seconds of at least one, but [`RecorderOptions`]
/// has public fields, and a directly constructed zero interval would keep
/// every tick target at `start` and spin the loop (issue #530).
const MIN_INTERVAL: Duration = Duration::from_millis(100);

/// The interval the recorder actually uses: `interval`, raised to
/// [`MIN_INTERVAL`] when shorter.
fn effective_interval(interval: Duration) -> Duration {
    interval.max(MIN_INTERVAL)
}

/// Entry point for the `record` subcommand.
pub async fn run(mut opts: RecorderOptions) -> Result<()> {
    // Normalize before anything reads it, so the header's `interval_ms`
    // reports the cadence the loop really runs at.
    opts.interval = effective_interval(opts.interval);
    let stop = Arc::new(StopSignal::default());
    install_signal_handlers(stop.clone());

    match opts.source {
        RecordSource::Local => run_local(opts, stop).await,
        RecordSource::Remote => run_remote(opts, stop).await,
    }
}

/// Create the recording file.
///
/// The default directory is derived from the environment, so it gets the check
/// of the other state files in the cache directory: it must not be a symbolic
/// link, and for root no other user may control it. A directory the operator
/// named is used as it is.
fn open_writer(opts: &RecorderOptions) -> Result<RotatingWriter> {
    let mut output = opts.output.clone();
    if opts.default_output_dir
        && let (Some(dir), Some(name)) = (opts.output.parent(), opts.output.file_name())
    {
        let checked = create_trusted_dir(dir).with_context(|| {
            format!(
                "cannot record to the default directory {}; name another file with --output",
                dir.display()
            )
        })?;
        output = checked.join(name);
    }
    RotatingWriter::new(&output, opts.codec, opts.max_size, opts.max_files)
        .with_context(|| format!("failed to open recording file {}", output.display()))
}

async fn run_local(opts: RecorderOptions, stop: Arc<StopSignal>) -> Result<()> {
    let collector = Arc::new(DefaultSnapshotCollector::new());
    let hosts = vec![collector.hostname()];

    let mut writer = open_writer(&opts)?;

    write_header(&mut writer, &opts, &hosts)?;
    // One gate for the whole run: a reader that hangs keeps one blocking
    // thread, and later ticks record the section as `busy` instead of
    // spawning another call into it every interval (issue #503).
    let gate = SectionGate::new();
    record_loop(&mut writer, &opts, stop, move |includes, timeout| {
        // Clone into the async move so the returned future is `'static`
        // and not tied to the short-lived `&SnapshotIncludes` reference
        // the closure is invoked with.
        let c = collector.clone();
        let inc = *includes;
        let gate = gate.clone();
        async move { collect_once_gated(c, &inc, timeout, &gate).await }
    })
    .await?;
    writer.finish().context("failed to finalize recording")?;
    Ok(())
}

async fn run_remote(opts: RecorderOptions, stop: Arc<StopSignal>) -> Result<()> {
    use crate::view::data_collection::{
        CollectionConfig, DataCollectionStrategy, RemoteCollectorBuilder,
    };

    // `--hosts` merged with the hostfile's hosts, resolved once: the
    // recorder does not reload the hostfile.
    let resolved = crate::view::data_collection::hostfile::resolve_hosts(
        &opts.hosts,
        opts.hostfile.as_deref(),
    )
    .with_context(|| {
        format!(
            "failed to load hostfile {}",
            opts.hostfile.as_deref().unwrap_or_default()
        )
    })?;
    for warning in &resolved.warnings {
        eprintln!("Warning: {warning}");
    }
    let hosts = resolved.hosts;
    if hosts.is_empty() {
        bail!("--source=remote found no valid hosts in --hosts or --hostfile");
    }
    // Before the first socket is opened.
    let descriptor_limit = crate::utils::fd_limit::raise_nofile_soft_limit();
    let collector = RemoteCollectorBuilder::new()
        .with_hosts(hosts.clone())
        .with_descriptor_limit(descriptor_limit)
        .build();
    for warning in collector.startup_warnings() {
        eprintln!("Warning: {warning}");
    }
    if collector.refused_hosts(&hosts) == hosts.len() {
        bail!("nothing to record: no host may be contacted (see the warning above)");
    }

    let mut writer = open_writer(&opts)?;

    // In remote mode the header `hosts` field carries the identifiers the
    // tabs and device rows use, so the replay side can reconstruct the tab
    // list even when no data frames arrive. The scrape targets themselves
    // stay out of the file: they may contain credentials (issue #566).
    let host_ids: Vec<String> = hosts
        .iter()
        .map(|host| crate::common::http_hosts::http_host_identifier(host))
        .collect();
    write_header(&mut writer, &opts, &host_ids)?;

    let start = std::time::Instant::now();
    let mut seq: u64 = 0;
    while !stop.is_stopped() {
        if let Some(limit) = opts.duration
            && start.elapsed() >= limit
        {
            break;
        }
        let config = CollectionConfig {
            interval: opts.interval.as_secs(),
            first_iteration: false,
            hosts: hosts.clone(),
        };
        match collector.collect(&config).await {
            Ok(data) => {
                let snap = snapshot_from_collection_data(&data, &opts);
                write_data_frame(&mut writer, &snap, seq)?;
                seq += 1;
            }
            Err(e) => {
                tracing::warn!(error = %e, "record: remote scrape failed");
            }
        }
        sleep_until_next(&opts, start, seq, &stop).await;
    }
    writer.finish().context("failed to finalize recording")?;
    Ok(())
}

async fn record_loop<F, Fut>(
    writer: &mut RotatingWriter,
    opts: &RecorderOptions,
    stop: Arc<StopSignal>,
    mut collect: F,
) -> Result<()>
where
    F: FnMut(&SnapshotIncludes, Duration) -> Fut,
    Fut: std::future::Future<Output = Snapshot>,
{
    let start = std::time::Instant::now();
    let mut seq: u64 = 0;
    // The snapshot collector runs every reader under a 5s timeout by
    // default; mirror that ceiling so a hung NVML call cannot block the
    // recorder indefinitely. Operators can extend the interval past 5s
    // safely; the timeout is per-reader, not per-cycle.
    let reader_timeout = Duration::from_millis(5_000);

    while !stop.is_stopped() {
        if let Some(limit) = opts.duration
            && start.elapsed() >= limit
        {
            break;
        }
        let snap = collect(&opts.includes, reader_timeout).await;
        write_data_frame(writer, &snap, seq)?;
        seq += 1;
        sleep_until_next(opts, start, seq, &stop).await;
    }
    Ok(())
}

/// Stop request shared between the signal handlers and the record loop.
///
/// The flag is what the loop checks between frames. The [`Notify`] wakes
/// the loop out of its inter-frame sleep at once, so the recorder needs no
/// periodic wakeups to notice a signal (it used to poll the flag every
/// 100 ms, issue #503).
///
/// [`Notify`]: tokio::sync::Notify
#[derive(Default)]
struct StopSignal {
    stopped: AtomicBool,
    notify: tokio::sync::Notify,
}

impl StopSignal {
    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }

    /// Request a stop. `notify_one` stores a permit when the loop is not
    /// sleeping at this moment (it is collecting or writing), so the next
    /// sleep returns immediately instead of missing the wakeup.
    fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        self.notify.notify_one();
    }
}

/// Sleep until the next tick boundary (fixed-interval recording) or
/// return early if SIGINT / SIGTERM landed.
async fn sleep_until_next(
    opts: &RecorderOptions,
    start: std::time::Instant,
    seq: u64,
    stop: &Arc<StopSignal>,
) {
    let target = start + opts.interval.saturating_mul(seq as u32);
    sleep_until_or_stopped(tokio::time::Instant::from_std(target), stop).await;
}

/// Sleep until `target`, waking as soon as a stop is requested. One timer
/// and one notification, no polling.
async fn sleep_until_or_stopped(target: tokio::time::Instant, stop: &StopSignal) {
    if stop.is_stopped() {
        return;
    }
    tokio::select! {
        _ = tokio::time::sleep_until(target) => {}
        _ = stop.notify.notified() => {}
    }
}

fn write_header(
    writer: &mut RotatingWriter,
    opts: &RecorderOptions,
    hosts: &[String],
) -> Result<()> {
    let header = json!({
        "schema": SNAPSHOT_SCHEMA_VERSION,
        "header": true,
        "interval_ms": opts.interval.as_millis() as u64,
        "hosts": hosts,
        "all_smi_version": env!("CARGO_PKG_VERSION"),
    });
    let mut line = serde_json::to_string(&header).context("failed to serialize header frame")?;
    line.push('\n');
    writer.write_line(line.as_bytes())?;
    Ok(())
}

fn write_data_frame(writer: &mut RotatingWriter, snapshot: &Snapshot, seq: u64) -> Result<()> {
    // Re-use the shared frame writer through an intermediate buffer. A
    // direct `write_frame_json(writer, snapshot)` would bypass the
    // rotation byte counter, so we buffer the line first and push it
    // through `write_line` which tracks size.
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    write_frame_json(&mut buf, snapshot).context("failed to serialize data frame")?;
    writer.write_line(&buf)?;

    if seq > 0 && seq.is_multiple_of(INDEX_EVERY_N_FRAMES) {
        let idx = json!({
            "schema": SNAPSHOT_SCHEMA_VERSION,
            "index": true,
            "seq": seq,
            "byte_offset": writer.active_bytes(),
        });
        let mut line = serde_json::to_string(&idx).context("failed to serialize index frame")?;
        line.push('\n');
        writer.write_line(line.as_bytes())?;
    }
    Ok(())
}

/// Build a `Snapshot` from the remote collector's aggregated view. Only
/// the sections the operator asked for via `--include` are populated,
/// matching the `snapshot` subcommand's behaviour.
fn snapshot_from_collection_data(
    data: &crate::view::data_collection::strategy::CollectionData,
    opts: &RecorderOptions,
) -> Snapshot {
    let mut snap = Snapshot {
        schema: SNAPSHOT_SCHEMA_VERSION,
        timestamp: jiff::Timestamp::now()
            .strftime("%Y-%m-%dT%H:%M:%SZ")
            .to_string(),
        hostname: "remote".to_string(),
        gpus: None,
        cpus: None,
        memory: None,
        chassis: None,
        processes: None,
        storage: None,
        errors: Vec::new(),
    };
    if opts.includes.gpu {
        snap.gpus = Some(data.gpu_info.clone());
    }
    if opts.includes.cpu {
        snap.cpus = Some(data.cpu_info.clone());
    }
    if opts.includes.memory {
        snap.memory = Some(data.memory_info.clone());
    }
    if opts.includes.chassis {
        snap.chassis = Some(data.chassis_info.clone());
    }
    if opts.includes.process {
        snap.processes = Some(data.process_info.clone());
    }
    snap
}

/// Register signal handlers to cleanly terminate the recorder on
/// SIGTERM / SIGINT (Ctrl-C). The record loop checks the flag between
/// frames and is woken out of its sleep by the notification, so we can
/// finish the in-flight frame, flush the encoder, and close the file
/// before exiting.
fn install_signal_handlers(stop: Arc<StopSignal>) {
    {
        let stop = stop.clone();
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            stop.stop();
        });
    }
    #[cfg(unix)]
    {
        let stop = stop.clone();
        tokio::spawn(async move {
            if let Ok(mut sig) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            {
                sig.recv().await;
                stop.stop();
            }
        });
    }
}

/// Parse a human-readable duration string (`"0"`, `"30s"`, `"5m"`,
/// `"1h"`, `"2d"`). Bare integers are treated as seconds.
/// `"0"` means "record until signal".
fn parse_duration(s: &str) -> Result<Option<Duration>> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed == "0" {
        return Ok(None);
    }
    let (num_part, unit_secs): (&str, u64) = if let Some(stripped) = trimmed.strip_suffix('s') {
        (stripped, 1)
    } else if let Some(stripped) = trimmed.strip_suffix('m') {
        (stripped, 60)
    } else if let Some(stripped) = trimmed.strip_suffix('h') {
        (stripped, 3_600)
    } else if let Some(stripped) = trimmed.strip_suffix('d') {
        (stripped, 86_400)
    } else {
        (trimmed, 1)
    };
    let n: u64 = num_part
        .parse()
        .map_err(|_| anyhow!("expected integer, got `{trimmed}`"))?;
    Ok(Some(Duration::from_secs(n.saturating_mul(unit_secs))))
}

/// Parse a size suffix (`"1K"`, `"10M"`, `"2G"`). Bare integers are
/// bytes. `0` disables rotation.
fn parse_byte_size(s: &str) -> Result<u64> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    let (num_part, mul): (&str, u64) = if let Some(stripped) = trimmed.strip_suffix('K') {
        (stripped, 1 << 10)
    } else if let Some(stripped) = trimmed.strip_suffix('M') {
        (stripped, 1 << 20)
    } else if let Some(stripped) = trimmed.strip_suffix('G') {
        (stripped, 1 << 30)
    } else {
        (trimmed, 1)
    };
    let n: u64 = num_part
        .parse()
        .map_err(|_| anyhow!("expected integer, got `{trimmed}`"))?;
    Ok(n.saturating_mul(mul))
}

fn codec_extension_mismatch(path: &Path, compress: Option<RecordCompression>) -> Option<String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    let ext_codec = match ext.as_deref() {
        Some("zst") => Some("zstd"),
        Some("gz") => Some("gzip"),
        _ => Some("plain"),
    };
    let forced = match compress? {
        RecordCompression::Zstd => "zstd",
        RecordCompression::Gzip => "gzip",
        RecordCompression::None => "plain",
    };
    match (ext_codec, forced) {
        (Some(e), f) if e != f => Some(format!(
            "--compress={f} overrides file extension `.{}` which suggests {e}",
            ext.unwrap_or_default()
        )),
        _ => None,
    }
}

/// Allow the CLI layer to re-expose `SnapshotOptions` via this module for
/// discovery, without making it a required re-export. The leading
/// underscore keeps it out of the dead-code lint.
fn _type_check_snapshot_reexport(_: SnapshotOptions) {}

#[cfg(test)]
mod remote_hostfile_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// A stop request ends the inter-frame sleep at once: notified 1.5 s
    /// into a 10 s interval, the sleep returns at 1.5 s. The old loop
    /// polled the flag every 100 ms instead.
    #[tokio::test(start_paused = true)]
    async fn sleep_returns_as_soon_as_a_stop_is_requested() {
        let stop = Arc::new(StopSignal::default());
        let started = tokio::time::Instant::now();
        let target = started + Duration::from_secs(10);

        let signal = stop.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1_500)).await;
            signal.stop();
        });

        sleep_until_or_stopped(target, &stop).await;
        assert_eq!(started.elapsed(), Duration::from_millis(1_500));
        assert!(stop.is_stopped());
    }

    /// Without a stop the sleep lasts exactly until the tick boundary,
    /// and a stop requested while the loop was busy (no sleeper to wake)
    /// still makes the next sleep return immediately.
    #[tokio::test(start_paused = true)]
    async fn sleep_runs_to_the_boundary_and_honours_an_earlier_stop() {
        let stop = StopSignal::default();
        let started = tokio::time::Instant::now();
        sleep_until_or_stopped(started + Duration::from_secs(10), &stop).await;
        assert_eq!(started.elapsed(), Duration::from_secs(10));

        stop.stop();
        let before = tokio::time::Instant::now();
        sleep_until_or_stopped(before + Duration::from_secs(10), &stop).await;
        assert_eq!(before.elapsed(), Duration::ZERO);
    }

    /// Issue #530: a zero interval is raised to the minimum at the point
    /// of use, and longer intervals pass through unchanged.
    #[test]
    fn a_zero_interval_is_raised_to_the_minimum() {
        assert_eq!(effective_interval(Duration::ZERO), MIN_INTERVAL);
        assert_eq!(effective_interval(Duration::from_nanos(1)), MIN_INTERVAL);
        assert_eq!(
            effective_interval(Duration::from_millis(300)),
            Duration::from_millis(300)
        );
        assert_eq!(
            effective_interval(Duration::from_secs(3)),
            Duration::from_secs(3)
        );
    }

    /// With the clamped interval, consecutive tick targets advance, so
    /// `sleep_until_next` actually sleeps instead of returning at once.
    #[tokio::test(start_paused = true)]
    async fn a_clamped_zero_interval_still_advances_the_tick() {
        let opts = RecorderOptions {
            output: PathBuf::from("unused.ndjson"),
            default_output_dir: false,
            interval: effective_interval(Duration::ZERO),
            duration: None,
            source: RecordSource::Local,
            hosts: Vec::new(),
            hostfile: None,
            includes: SnapshotIncludes {
                gpu: true,
                cpu: false,
                memory: false,
                chassis: false,
                process: false,
                storage: false,
            },
            max_size: 0,
            max_files: 1,
            codec: Codec::Plain,
        };
        let stop = Arc::new(StopSignal::default());
        let start = std::time::Instant::now();
        let before = tokio::time::Instant::now();
        sleep_until_next(&opts, start, 3, &stop).await;
        assert!(
            before.elapsed() >= MIN_INTERVAL * 2,
            "{:?}",
            before.elapsed()
        );
    }

    #[test]
    fn parse_duration_accepts_suffixes() {
        assert_eq!(parse_duration("0").unwrap(), None);
        assert_eq!(parse_duration("30").unwrap(), Some(Duration::from_secs(30)));
        assert_eq!(
            parse_duration("30s").unwrap(),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            parse_duration("5m").unwrap(),
            Some(Duration::from_secs(300))
        );
        assert_eq!(
            parse_duration("1h").unwrap(),
            Some(Duration::from_secs(3_600))
        );
        assert_eq!(
            parse_duration("2d").unwrap(),
            Some(Duration::from_secs(172_800))
        );
    }

    #[test]
    fn parse_duration_rejects_junk() {
        assert!(parse_duration("abc").is_err());
        assert!(parse_duration("5x").is_err());
    }

    #[test]
    fn parse_byte_size_accepts_suffixes() {
        assert_eq!(parse_byte_size("0").unwrap(), 0);
        assert_eq!(parse_byte_size("1024").unwrap(), 1024);
        assert_eq!(parse_byte_size("1K").unwrap(), 1024);
        assert_eq!(parse_byte_size("1M").unwrap(), 1 << 20);
        assert_eq!(parse_byte_size("2G").unwrap(), 2 << 30);
    }

    /// Build a minimal valid `RecordArgs` for resolver tests. Defaults
    /// match the clap-compiled defaults (`--source=local`,
    /// `--include=gpu,cpu,memory,chassis`, etc.) so
    /// `from_args_with_settings` passes its hosts and includes checks
    /// without further setup. Callers tweak `output` to exercise the
    /// path-resolution precedence.
    fn record_args(output: Option<PathBuf>) -> RecordArgs {
        RecordArgs {
            output,
            interval: 3,
            duration: "0".to_string(),
            source: RecordSource::Local,
            hosts: None,
            hostfile: None,
            include: vec![
                "gpu".to_string(),
                "cpu".to_string(),
                "memory".to_string(),
                "chassis".to_string(),
            ],
            max_size: "100M".to_string(),
            max_files: 10,
            compress: None,
        }
    }

    #[test]
    fn remote_record_normalizes_mixed_host_separators() {
        let mut args = record_args(Some(PathBuf::from("cluster.ndjson")));
        args.source = RecordSource::Remote;
        args.hosts = Some(vec![
            "host-a:9090, https://host-b:9443".to_string(),
            "[2001:db8::1]:9090".to_string(),
        ]);

        let opts = RecorderOptions::from_args(&args).unwrap();
        assert_eq!(
            opts.hosts,
            vec!["host-a:9090", "https://host-b:9443", "[2001:db8::1]:9090"]
        );
    }

    /// No `-o`, no config: the default basename should resolve to the
    /// platform cache helper's `records/` subdirectory (issue #229).
    /// When `cache_dir()` returns `None` (no home-like dir resolvable —
    /// bare CI shells, containers without `$HOME`) the resolver falls
    /// back to just `DEFAULT_BASENAME` in the current working directory.
    #[test]
    fn resolve_output_no_cli_no_config() {
        let args = record_args(None);
        let opts = RecorderOptions::from_args_with_settings(&args, None).unwrap();
        let expected = match crate::common::paths::cache_dir() {
            Some(c) => c.join("records").join(DEFAULT_BASENAME),
            None => PathBuf::from(DEFAULT_BASENAME),
        };
        assert_eq!(opts.output, expected);
    }

    /// No `-o`, no config, `cache_dir()` resolves: the default basename
    /// must land under `<cache>/all-smi/records/`. Guards the issue-#229
    /// promise that record output goes through `paths::cache_dir()` on
    /// every supported platform.
    #[test]
    fn resolve_output_no_cli_no_config_uses_platform_cache_dir() {
        let Some(cache) = crate::common::paths::cache_dir() else {
            // Skip when no home-like directory is available — same
            // pattern as `config_dir_ends_with_app_name`.
            return;
        };
        let args = record_args(None);
        let opts = RecorderOptions::from_args_with_settings(&args, None).unwrap();
        assert_eq!(opts.output, cache.join("records").join(DEFAULT_BASENAME));
    }

    /// No `-o` in the real CLI binary: main loads compiled defaults
    /// into `Settings` even when no config file exists, so the
    /// user-facing default still delegates to the platform cache helper.
    /// This guards `record --help`, README, and resolver behaviour from
    /// drifting apart again.
    #[test]
    fn resolve_output_no_cli_with_compiled_record_settings_uses_cache_dir() {
        let args = record_args(None);
        let settings = crate::common::config_file::Settings::default().record;
        let opts = RecorderOptions::from_args_with_settings(&args, Some(&settings)).unwrap();
        let expected = match crate::common::paths::cache_dir() {
            Some(c) => c.join("records").join(DEFAULT_BASENAME),
            None => PathBuf::from(DEFAULT_BASENAME),
        };
        assert_eq!(opts.output, expected);
    }

    #[test]
    fn only_the_cache_directory_counts_as_the_default() {
        let configured = RecordSettings {
            output_dir: Some("/tmp/all-smi-records".to_string()),
            compress: "zstd".to_string(),
        };
        let default_dir = |output: Option<&str>, settings| {
            let args = record_args(output.map(PathBuf::from));
            let opts = RecorderOptions::from_args_with_settings(&args, settings).unwrap();
            opts.default_output_dir
        };
        assert_eq!(
            default_dir(None, None),
            crate::common::paths::cache_dir().is_some()
        );
        assert!(!default_dir(None, Some(&configured)));
        assert!(!default_dir(Some("x.ndjson"), None));
    }

    #[cfg(unix)]
    #[test]
    fn a_default_directory_that_is_a_link_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let link = root.path().join("records");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let args = record_args(Some(link.join("out.ndjson")));
        let mut opts = RecorderOptions::from_args(&args).unwrap();
        opts.default_output_dir = true;
        let error = open_writer(&opts).err().expect("must be refused");
        assert!(format!("{error:#}").contains("symbolic link"), "{error:#}");
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);

        // The same directory, named by the operator.
        opts.default_output_dir = false;
        open_writer(&opts).unwrap();
        assert!(target.join("out.ndjson").exists());
    }

    /// No `-o`, config `output_dir` set: the default basename should be
    /// placed under the configured directory. Uses an absolute path so
    /// tilde expansion is a no-op and the assertion is portable.
    #[test]
    fn resolve_output_no_cli_with_config_dir() {
        let args = record_args(None);
        let settings = RecordSettings {
            output_dir: Some("/tmp/all-smi-records".to_string()),
            compress: "zstd".to_string(),
        };
        let opts = RecorderOptions::from_args_with_settings(&args, Some(&settings)).unwrap();
        assert_eq!(
            opts.output,
            PathBuf::from("/tmp/all-smi-records/all-smi-record.ndjson.zst")
        );
    }

    /// Regression guard for the silent-redirect bug fixed in #223:
    /// explicit `-o all-smi-record.ndjson.zst` (a path that happens to
    /// equal `DEFAULT_BASENAME`) must be honored verbatim, even when
    /// the config has `output_dir` set. The previous string-sentinel
    /// resolver silently redirected this path under the cache dir.
    #[test]
    fn resolve_output_explicit_matching_basename_is_honored() {
        let args = record_args(Some(PathBuf::from(DEFAULT_BASENAME)));
        let settings = RecordSettings {
            output_dir: Some("/tmp/all-smi-records".to_string()),
            compress: "zstd".to_string(),
        };
        let opts = RecorderOptions::from_args_with_settings(&args, Some(&settings)).unwrap();
        assert_eq!(opts.output, PathBuf::from(DEFAULT_BASENAME));
    }

    /// Explicit `-o /var/log/cluster.ndjson.zst` must always be honored
    /// verbatim, regardless of whether a config layer is present.
    #[test]
    fn resolve_output_explicit_absolute_path_is_honored() {
        let explicit = PathBuf::from("/var/log/cluster.ndjson.zst");
        // Without config.
        let args = record_args(Some(explicit.clone()));
        let opts = RecorderOptions::from_args_with_settings(&args, None).unwrap();
        assert_eq!(opts.output, explicit);
        // And with config that sets `output_dir` — explicit `-o` still wins.
        let args = record_args(Some(explicit.clone()));
        let settings = RecordSettings {
            output_dir: Some("/tmp/all-smi-records".to_string()),
            compress: "zstd".to_string(),
        };
        let opts = RecorderOptions::from_args_with_settings(&args, Some(&settings)).unwrap();
        assert_eq!(opts.output, explicit);
    }

    /// A whitespace-only `output_dir` in the TOML config must be treated as
    /// "not configured" — it must not be passed through as a literal path like
    /// `"   /all-smi-record.ndjson.zst"`. The resolver trims before the
    /// `is_empty()` guard so `"   "` falls through to the platform cache
    /// helper (or the CWD fallback), matching how WAL handles a whitespace-only
    /// `wal_path` in `resolve_wal_path()`.
    #[test]
    fn resolve_output_whitespace_only_config_dir_falls_through() {
        let args = record_args(None);
        let settings = RecordSettings {
            output_dir: Some("   ".to_string()),
            compress: "zstd".to_string(),
        };
        let opts = RecorderOptions::from_args_with_settings(&args, Some(&settings)).unwrap();
        let s = opts.output.to_string_lossy();
        assert!(
            !s.starts_with("   "),
            "whitespace-only config_dir leaked into output: {s}"
        );
    }

    /// No `-o`, config `output_dir` contains a tilde prefix: the resolver
    /// must call `expand_tilde` so `~/my-records` resolves to the user's
    /// home directory rather than a literal `~/my-records` path. The expected
    /// value is computed by calling the same `expand_tilde` helper the
    /// resolver uses, so the assertion is portable across environments where
    /// `$HOME` may or may not be set.
    #[test]
    fn resolve_output_no_cli_with_tilde_config_dir() {
        let args = record_args(None);
        let settings = RecordSettings {
            output_dir: Some("~/my-records".to_string()),
            compress: "zstd".to_string(),
        };
        let opts = RecorderOptions::from_args_with_settings(&args, Some(&settings)).unwrap();
        let expected = crate::common::paths::expand_tilde(std::path::Path::new("~/my-records"))
            .join(DEFAULT_BASENAME);
        assert_eq!(opts.output, expected);
    }

    /// A target with userinfo is scraped with it, and recorded without it
    /// (issue #566).
    #[tokio::test]
    async fn remote_header_has_host_identifiers_and_scraping_keeps_the_target() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (request_tx, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    match socket.read_u8().await {
                        Ok(byte) => request.push(byte),
                        Err(_) => break,
                    }
                }
                let _ = request_tx.send(String::from_utf8_lossy(&request).to_lowercase());
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                    .await;
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("remote.ndjson");
        let mut args = record_args(Some(output.clone()));
        args.source = RecordSource::Remote;
        args.hosts = Some(vec![format!("http://user:pass@{address}")]);
        args.interval = 1;
        args.duration = "1s".to_string();
        let opts = RecorderOptions::from_args(&args).unwrap();
        run_remote(opts, Arc::new(StopSignal::default()))
            .await
            .unwrap();
        server.abort();

        let recorded = std::fs::read_to_string(&output).unwrap();
        let header: serde_json::Value =
            serde_json::from_str(recorded.lines().next().unwrap()).unwrap();
        assert_eq!(header["hosts"], json!([address.to_string()]));
        assert!(!recorded.contains("user:pass"), "{recorded}");

        let request = requests.recv().await.expect("the target was scraped");
        assert!(request.contains("authorization: basic "), "{request}");
    }
}
