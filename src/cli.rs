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

use std::net::IpAddr;
use std::path::PathBuf;

use clap::{CommandFactory, Parser, Subcommand, ValueEnum};

use crate::common::config::INTERVAL_SECS_RANGE;
use crate::common::config_file::Settings;
use crate::device::process_list::{CommandPolicy, ProcessPolicy, ProcessScope};

use crate::common::paths;

// Config subcommand argument types live in a sibling module so the main
// CLI file stays within the 500-line soft limit.
pub use crate::cli_config::{
    ConfigAction, ConfigArgs, ConfigPathArgs, ConfigPrintArgs, ConfigPrintFormat,
    ConfigValidateArgs,
};
// Service subcommand argument types, same rationale (issue #309).
pub use crate::cli_service::{ServiceAction, ServiceArgs};

/// Energy Session help block — appended at the end of `--help`.
///
/// Public because `main.rs` composes it with the dynamic
/// "Configuration file" block (which has to be built at runtime to print
/// the resolved per-user config path) before injecting the combined
/// string via `Command::after_help`. See [`build_command_with_runtime_help`].
pub const ENERGY_HELP: &str = "Energy Session (TUI):
  Shows accumulated energy (kWh), avg power, and estimated cost since the
  process started. Press R in the TUI to reset the session counter (the
  Prometheus all_smi_energy_consumed_joules_total counter is unaffected).

  Configure via [energy] in the TOML config (see `all-smi config path`
  for the active path) or these environment variables (override the
  config file):
    ALL_SMI_ENERGY_PRICE         $/kWh price (default 0.12; invalid hides cost)
    ALL_SMI_ENERGY_CURRENCY      Display currency code (default USD)
    ALL_SMI_ENERGY_NO_COST=1     Hide cost column; still show kWh
    ALL_SMI_ENERGY_WAL_PATH      WAL file path (default <platform cache dir>/all-smi/energy-wal.bin)
    ALL_SMI_ENERGY_NO_WAL=1      Disable disk WAL (in-memory counters only)
    ALL_SMI_ENERGY_GAP_SECONDS   Gap threshold for trapezoid→hold-last (1..=3600, default 10)";

#[derive(Parser)]
#[command(author, version, about, long_about = None)]
pub struct Cli {
    /// Override the default TOML config file path. When omitted, the loader
    /// probes the platform-appropriate locations (run `all-smi config path`
    /// to print the resolved location, or see the "Configuration file"
    /// block at the bottom of this help text). A missing or malformed file
    /// passed explicitly here is a hard error; implicit discovery silently
    /// falls back to defaults.
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Run in API mode, exposing metrics in Prometheus format.
    Api(ApiArgs),
    /// Run in local mode, monitoring local GPUs/NPUs. (default)
    Local(LocalArgs),
    /// Run in remote view mode, monitoring remote nodes via API endpoints.
    View(ViewArgs),
    /// Collect a one-shot machine-readable snapshot of hardware state.
    ///
    /// Emits JSON (default), CSV, or Prometheus exposition to stdout or a file.
    /// Intended for scripting, CI probes, Slurm prolog/epilog hooks, and quick
    /// `jq`/`yq` piping. Does not start a long-running server.
    Snapshot(SnapshotArgs),
    /// Record a live metric stream to an NDJSON file for later replay.
    ///
    /// Each collection cycle produces one JSON line whose shape matches the
    /// `snapshot` subcommand (same serializer). Subsequent `all-smi view
    /// --replay <file>` invocations reconstruct the exact TUI frames the
    /// operator would have seen live, making post-hoc incident investigation
    /// possible without a Prometheus retention store.
    Record(RecordArgs),
    /// Run self-diagnosis checks and optionally produce a support bundle.
    ///
    /// Emits a PASS/WARN/FAIL/SKIP report covering platform, privileges,
    /// container runtime, every supported hardware backend (NVIDIA, AMD,
    /// Intel GPU, Apple, Gaudi, TPU, Tenstorrent, Rebellions, Furiosa,
    /// AWS Neuron, Windows), the relevant environment variables, and optional remote
    /// endpoint connectivity. Every check is read-only and bounded by a
    /// hard 3-second timeout.
    Doctor(DoctorArgs),
    /// Inspect, initialise, or validate the TOML configuration file.
    /// See `all-smi config --help` for subcommands.
    Config(ConfigArgs),
    /// Install and control `all-smi api` as a supervised background
    /// service.
    ///
    /// On Linux and macOS, the system scope requires root and registers
    /// the service machine-wide; `--user` installs a per-user service
    /// with no elevation. Runtime settings stay in the environment file
    /// and the TOML config, so changing a port never requires
    /// reinstalling.
    /// Linux (systemd), macOS (launchd), and Windows (Service Control
    /// Manager) are supported. `--user` applies to Linux and macOS but
    /// has no meaning on Windows, where the Service Control Manager has
    /// no per-user scope.
    /// See `all-smi service --help` for subcommands.
    Service(ServiceArgs),
}

#[derive(Parser, Clone)]
pub struct ApiArgs {
    /// The IPv4 or IPv6 address to listen on for the API server.
    ///
    /// `127.0.0.1` or `::1` accepts connections from this host only,
    /// `0.0.0.0` on every IPv4 interface, and `::` on every IPv6
    /// interface. When omitted, value is taken from the config file, the
    /// `ALL_SMI_API_BIND` env var, or the compiled default (0.0.0.0).
    #[arg(long, value_name = "ADDR")]
    pub bind: Option<IpAddr>,
    /// The port to listen on for the API server. Use 0 to disable TCP listener.
    ///
    /// When omitted, value is taken from the config file, the
    /// `ALL_SMI_API_PORT` env var, or the compiled default (9090).
    #[arg(short, long)]
    pub port: Option<u16>,
    /// The interval in seconds at which to update the GPU information (1 to 3600).
    ///
    /// When omitted, value is taken from the config file, the
    /// `ALL_SMI_API_INTERVAL_SECS` env var, or the compiled default (3).
    #[arg(short, long, value_parser = clap::value_parser!(u64).range(INTERVAL_SECS_RANGE))]
    pub interval: Option<u64>,
    /// Include the process list in the API output.
    ///
    /// Use `--processes` or `--processes=true` to force-enable,
    /// `--processes=false` to force-disable. When omitted, value is
    /// taken from the config file or the `ALL_SMI_API_PROCESSES` env
    /// var. An explicit CLI value overrides either source, including
    /// turning off a value enabled by the config file.
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub processes: Option<bool>,
    /// Which processes to export when the process list is on.
    ///
    /// `gpu` exports processes that use an accelerator. `all` also
    /// exports every other process on the host, with its user and
    /// command line, on NVIDIA, Jetson, Tenstorrent, and Windows AMD
    /// and Intel hosts. When omitted, value is taken from the config
    /// file, the `ALL_SMI_API_PROCESS_SCOPE` env var, or the compiled
    /// default (gpu).
    #[arg(long, value_enum)]
    pub process_scope: Option<ProcessScope>,
    /// How much of each process's command line to export.
    ///
    /// `full` exports the command line, `argv0` only the text up to the
    /// first whitespace, `omit` an empty string. When omitted, value is
    /// taken from the config file, the `ALL_SMI_API_PROCESS_COMMAND`
    /// env var, or the compiled default (full).
    #[arg(long, value_enum)]
    pub process_command: Option<CommandPolicy>,
    /// Unix domain socket path for local IPC (Unix only).
    ///
    /// Without a value, uses `all-smi.sock` in the first usable of: the
    /// systemd `$RUNTIME_DIRECTORY`; `/var/run` as root;
    /// `$XDG_RUNTIME_DIR`; and `all-smi-<uid>` in the temporary
    /// directory, which only the user can access. The log names the path.
    #[cfg(unix)]
    #[arg(short, long, num_args = 0..=1, default_missing_value = "")]
    pub socket: Option<String>,
}

impl ApiArgs {
    /// No option given, for call sites without a command line: the
    /// `default_mode` redispatch in `main.rs` and the Windows service host.
    pub fn empty() -> Self {
        Self {
            bind: None,
            port: None,
            interval: None,
            processes: None,
            process_scope: None,
            process_command: None,
            #[cfg(unix)]
            socket: None,
        }
    }

    /// Fill every option the command line left out from the merged config
    /// file and environment, so an explicit option wins over both.
    pub fn merge_settings(&mut self, settings: &Settings) {
        let api = &settings.api;
        self.bind.get_or_insert(api.bind);
        self.port.get_or_insert(api.port);
        self.interval.get_or_insert(api.interval_secs);
        // `Some(false)` is an explicit `--processes=false` and stays.
        self.processes.get_or_insert(api.processes);
        self.process_scope.get_or_insert(api.process_scope);
        self.process_command.get_or_insert(api.process_command);
        #[cfg(unix)]
        if self.socket.is_none() {
            use crate::common::config_file::SocketSetting;
            self.socket = match &api.socket {
                SocketSetting::Unset | SocketSetting::Bool(false) => None,
                SocketSetting::Bool(true) => Some(String::new()),
                SocketSetting::Path(p) => Some(p.clone()),
            };
        }
    }

    /// The process settings these arguments resolve to. Options left unset
    /// take the compiled default, so callers merge the config file and the
    /// environment first.
    pub fn process_policy(&self) -> ProcessPolicy {
        ProcessPolicy {
            enabled: self.processes.unwrap_or(false),
            scope: self.process_scope.unwrap_or_default(),
            command: self.process_command.unwrap_or_default(),
        }
    }
}

#[derive(Parser, Clone)]
pub struct LocalArgs {
    /// The interval in seconds at which to update the GPU information (1 to 3600).
    #[arg(short, long, value_parser = clap::value_parser!(u64).range(INTERVAL_SECS_RANGE))]
    pub interval: Option<u64>,
    /// Hide storage rows in the TUI while continuing to collect storage data.
    #[arg(long)]
    pub hide_storage: bool,
    /// Temperature in Celsius at which GPUs trigger a `warn` alert.
    /// The matching `crit` threshold is auto-set 10°C higher unless an
    /// explicit config file overrides it.
    #[arg(long)]
    pub alert_temp: Option<u32>,
    /// Minutes of sustained idle utilization (below `util_idle_pct`) after
    /// which the alerter emits an `ok → warn` transition.
    #[arg(long)]
    pub alert_util_low_mins: Option<u32>,
}

#[derive(Parser, Clone)]
pub struct ViewArgs {
    /// Remote HTTP endpoints separated by spaces and/or commas.
    ///
    /// Examples: `--hosts node-a:9090 node-b:9090`,
    /// `--hosts node-a:9090,node-b:9090`, or a mixture of both forms.
    /// Explicit `http://` and `https://` schemes are preserved.
    #[arg(long, num_args = 1..)]
    pub hosts: Option<Vec<String>>,
    /// A file containing a list of host addresses to connect to for remote monitoring.
    #[arg(long)]
    pub hostfile: Option<String>,
    /// The interval in seconds at which to update the GPU information (1 to 3600). If not specified, uses adaptive interval based on node count.
    #[arg(short, long, value_parser = clap::value_parser!(u64).range(INTERVAL_SECS_RANGE))]
    pub interval: Option<u64>,
    /// Hide storage rows in the TUI while continuing to collect storage data.
    #[arg(long)]
    pub hide_storage: bool,
    /// Temperature in Celsius at which GPUs trigger a `warn` alert.
    /// The matching `crit` threshold is auto-set 10°C higher unless an
    /// explicit config file overrides it.
    #[arg(long)]
    pub alert_temp: Option<u32>,
    /// Minutes of sustained idle utilization (below `util_idle_pct`) after
    /// which the alerter emits an `ok → warn` transition.
    #[arg(long)]
    pub alert_util_low_mins: Option<u32>,

    // --- Replay mode (issue #187) --------------------------------------
    /// Replay a recorded NDJSON stream instead of collecting live data.
    ///
    /// Accepts `.ndjson`, `.ndjson.zst`, `.ndjson.gz` — compression is
    /// auto-detected from the file extension. In replay mode `--hosts`
    /// and `--hostfile` are ignored; tabs and GPUs come entirely from the
    /// recorded frames.
    #[arg(long)]
    pub replay: Option<PathBuf>,
    /// Playback speed multiplier for `--replay`. Valid discrete values:
    /// 0.25, 0.5, 1.0 (default), 2.0, 4.0, 8.0. Other values are accepted
    /// at startup but the in-TUI `+`/`-` controls cycle through the
    /// discrete ladder.
    #[arg(long, default_value_t = 1.0)]
    pub speed: f32,
    /// Seek to the given timecode (`HH:MM:SS`, `MM:SS`, or bare seconds)
    /// before starting playback.
    #[arg(long)]
    pub start: Option<String>,
    /// Loop playback: when the last frame is reached, jump back to the
    /// first frame and continue.
    #[arg(long = "loop")]
    pub replay_loop: bool,

    // --- Agentless SSH transport (issue #194) --------------------------
    /// Comma-separated list of SSH targets (`user@host[:port]`).
    ///
    /// When set, `view` connects to each target over SSH and runs
    /// `all-smi snapshot --format json` when installed, or falls back
    /// to `nvidia-smi` / `rocm-smi` per `--ssh-fallback`. Mutually
    /// exclusive with `--hosts` / `--hostfile`.
    #[arg(long)]
    pub ssh: Option<String>,

    /// Path to a hostfile listing one `user@host[:port]` target per line.
    /// `#` comments and blank lines are ignored.
    #[arg(long = "ssh-hostfile")]
    pub ssh_hostfile: Option<PathBuf>,

    /// Explicit SSH private key path. Overrides the default probe of
    /// `~/.ssh/id_ed25519`, `~/.ssh/id_ecdsa`, `~/.ssh/id_rsa`.
    #[arg(long = "ssh-key")]
    pub ssh_key: Option<PathBuf>,

    /// OpenSSH config file path. This option is accepted for compatibility
    /// but currently has no effect; connection settings are taken from the
    /// other SSH flags.
    #[arg(long = "ssh-config")]
    pub ssh_config: Option<PathBuf>,

    /// Host-key policy: `yes` (default, refuse unknown), `accept-new`
    /// (TOFU), `no` (accept any key without verification).
    #[arg(long = "ssh-strict-host-key", default_value = "yes")]
    pub ssh_strict_host_key: String,

    /// Per-target limit in seconds for the TCP connect, SSH handshake, and
    /// authentication together. Remote commands have a separate fixed
    /// 15-second execution timeout.
    #[arg(long = "ssh-timeout-secs", default_value_t = 10)]
    pub ssh_timeout_secs: u64,

    /// Comma-separated fallback probe order (`nvidia-smi`, `rocm-smi`,
    /// `none`). When omitted, both fallbacks are enabled.
    #[arg(long = "ssh-fallback")]
    pub ssh_fallback: Option<String>,

    /// Path to the known_hosts file for strict / accept-new verification.
    /// Defaults to `~/.ssh/known_hosts`.
    #[arg(long = "ssh-known-hosts")]
    pub ssh_known_hosts: Option<PathBuf>,

    /// Maximum concurrent SSH connections (semaphore-limited). Hosts
    /// beyond this cap stagger their initial connection attempts.
    #[arg(long = "ssh-concurrency", default_value_t = 32)]
    pub ssh_concurrency: usize,
}

impl ViewArgs {
    /// Constructor used by synthetic call sites (tests, the `default_mode`
    /// redispatch in `main.rs`, and the local-mode runner that only
    /// needs the interval / alert CLI flags). Keeps every callsite in
    /// one place so adding a new `ViewArgs` field doesn't force
    /// touching each synthetic site.
    pub fn empty() -> Self {
        Self {
            hosts: None,
            hostfile: None,
            interval: None,
            hide_storage: false,
            alert_temp: None,
            alert_util_low_mins: None,
            replay: None,
            speed: 1.0,
            start: None,
            replay_loop: false,
            ssh: None,
            ssh_hostfile: None,
            ssh_key: None,
            ssh_config: None,
            ssh_strict_host_key: "yes".to_string(),
            ssh_timeout_secs: 10,
            ssh_fallback: None,
            ssh_known_hosts: None,
            ssh_concurrency: 32,
        }
    }
}

/// Output format for the `snapshot` subcommand.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum SnapshotFormat {
    /// JSON object (or JSON array when `--samples > 1`).
    Json,
    /// Flat CSV with a header row.
    Csv,
    /// Prometheus exposition format.
    ///
    /// MUST match byte-for-byte the output of the `api` subcommand's
    /// `/metrics` endpoint for the same collection cycle.
    Prometheus,
}

impl std::fmt::Display for SnapshotFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Json => write!(f, "json"),
            Self::Csv => write!(f, "csv"),
            Self::Prometheus => write!(f, "prometheus"),
        }
    }
}

#[derive(Parser, Clone)]
pub struct SnapshotArgs {
    /// Output format.
    #[arg(long, value_enum, default_value_t = SnapshotFormat::Json)]
    pub format: SnapshotFormat,

    /// Pretty-print JSON output. Auto-off when stdout is not a TTY.
    ///
    /// Use `--pretty=false` to force compact output; use `--pretty=true` to
    /// force pretty output even when piping.
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub pretty: Option<bool>,

    /// Sections to include in the output. Comma-separated.
    ///
    /// Valid values: `gpu`, `cpu`, `memory`, `chassis`, `process`, `storage`.
    /// `process` and `storage` are opt-in because they are expensive.
    #[arg(long, value_delimiter = ',', default_value = "gpu,cpu,memory,chassis")]
    pub include: Vec<String>,

    /// Comma-separated dot-path fields to select for CSV column layout.
    ///
    /// When omitted, CSV output uses a sensible default per included section.
    /// Dot paths are resolved against the device's JSON representation; missing
    /// paths yield empty cells rather than errors. Example:
    /// `--query index,name,utilization,memory.used,memory.total`.
    #[arg(long, value_delimiter = ',')]
    pub query: Vec<String>,

    /// Collect multiple samples spaced `--interval` seconds apart.
    #[arg(long, default_value_t = 1)]
    pub samples: u32,

    /// Seconds between samples. Requires `--samples > 1` to have any effect.
    #[arg(long, default_value_t = 0)]
    pub interval: u64,

    /// Per-reader timeout in milliseconds.
    ///
    /// Slow readers (TPU, Gaudi) that exceed this budget are recorded in the
    /// top-level `errors` array (JSON) / `errors` column (CSV) / stderr
    /// (Prometheus) instead of hanging the process.
    #[arg(long, default_value_t = 5_000)]
    pub timeout_ms: u64,

    /// Write output to this file instead of stdout. Use `-` for stdout.
    ///
    /// On Unix the file is created with mode `0o600` (owner-only) and the
    /// writer refuses to follow symlinks; the command fails if the target
    /// path already exists as a symlink. The write is atomic: output first
    /// goes to a sibling `<path>.tmp` file, is fsynced, then renamed over
    /// the destination. On Windows the file is opened with exclusive
    /// sharing to prevent concurrent access while it is written.
    #[arg(long, short)]
    pub output: Option<String>,
}

impl SnapshotArgs {
    /// Parse and normalise `--include` into a [`SnapshotIncludes`] flag set.
    ///
    /// Unknown section names produce an error with a descriptive message —
    /// clap reports this as a runtime error rather than a flag parse error,
    /// so the caller can surface it through the standard `anyhow` chain.
    pub fn includes(&self) -> Result<SnapshotIncludes, String> {
        let mut set = SnapshotIncludes::default();
        for raw in &self.include {
            let name = raw.trim().to_ascii_lowercase();
            match name.as_str() {
                "" => continue,
                "gpu" => set.gpu = true,
                "cpu" => set.cpu = true,
                "memory" => set.memory = true,
                "chassis" => set.chassis = true,
                "process" | "processes" => set.process = true,
                "storage" | "disk" => set.storage = true,
                other => {
                    return Err(format!(
                        "unknown --include section `{other}` (valid: gpu, cpu, memory, chassis, process, storage)"
                    ));
                }
            }
        }
        Ok(set)
    }
}

/// Which sections are requested for the snapshot.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct SnapshotIncludes {
    pub gpu: bool,
    pub cpu: bool,
    pub memory: bool,
    pub chassis: bool,
    pub process: bool,
    pub storage: bool,
}

impl SnapshotIncludes {
    /// Returns `true` if no section was requested.
    pub fn is_empty(&self) -> bool {
        !(self.gpu || self.cpu || self.memory || self.chassis || self.process || self.storage)
    }
}

/// Source of live data for the `record` subcommand.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum RecordSource {
    /// Collect from the local hardware readers (default).
    #[default]
    Local,
    /// Scrape remote `/metrics` endpoints — requires `--hosts` or
    /// `--hostfile`. Uses the same HTTP path as `view`.
    Remote,
}

impl std::fmt::Display for RecordSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Local => write!(f, "local"),
            Self::Remote => write!(f, "remote"),
        }
    }
}

/// Explicit compression codec for `record --compress`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum RecordCompression {
    /// zstd — default on recent platforms, small + fast.
    #[default]
    Zstd,
    /// gzip — universally available, slightly larger output.
    Gzip,
    /// No compression (pure NDJSON).
    None,
}

impl std::fmt::Display for RecordCompression {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Zstd => write!(f, "zstd"),
            Self::Gzip => write!(f, "gzip"),
            Self::None => write!(f, "none"),
        }
    }
}

#[derive(Parser, Clone, Debug)]
pub struct RecordArgs {
    /// Output path for the NDJSON stream.
    #[arg(
        long,
        short = 'o',
        long_help = "Output path for the NDJSON stream.\n\n\
            When omitted, the file lands under the `record.output_dir` config \
            value (if set), otherwise under the platform cache directory's \
            `all-smi/records/` subdirectory, with basename \
            `all-smi-record.ndjson.zst`. The platform cache directory is \
            `$XDG_CACHE_HOME` (or `~/.cache`) on Linux, `~/Library/Caches` on \
            macOS, and `%LOCALAPPDATA%` on Windows. If no home-like directory \
            is resolvable, the file is written to the current working \
            directory as `all-smi-record.ndjson.zst`.\n\n\
            Extension drives compression: `.ndjson.zst` → zstd, \
            `.ndjson.gz` → gzip, anything else → plain NDJSON. Use \
            `--compress` to override detection."
    )]
    pub output: Option<PathBuf>,

    /// Interval in seconds between frames.
    #[arg(long, short = 'i', default_value_t = 3)]
    pub interval: u64,

    /// How long to record. `0` (or negative via env overrides) means
    /// record until `SIGTERM`/`SIGINT`. Accepts a bare integer (seconds)
    /// or a suffixed form like `30s`, `5m`, `1h`, `1d`.
    #[arg(long, default_value = "0")]
    pub duration: String,

    /// Live data source.
    #[arg(long, value_enum, default_value_t = RecordSource::Local)]
    pub source: RecordSource,

    /// Remote HTTP endpoints separated by spaces and/or commas when
    /// `--source=remote`. Explicit HTTP and HTTPS schemes are preserved.
    #[arg(long, num_args = 1..)]
    pub hosts: Option<Vec<String>>,

    /// File containing remote hosts (one per line) when `--source=remote`.
    #[arg(long)]
    pub hostfile: Option<String>,

    /// Sections to include in each frame. Comma-separated.
    /// Valid values: `gpu`, `cpu`, `memory`, `chassis`, `process`.
    #[arg(long, value_delimiter = ',', default_value = "gpu,cpu,memory,chassis")]
    pub include: Vec<String>,

    /// Rotation threshold for the active segment. Accepts a size in bytes
    /// (`1048576`) or with suffix (`1K`, `10M`, `2G`). `0` disables
    /// rotation. For example, `--max-size 1K --max-files 3` caps the
    /// retained stream to three segments of at most 1 KiB each.
    #[arg(long, default_value = "100M")]
    pub max_size: String,

    /// Maximum number of rotated segments to keep (including the active
    /// one). Oldest segment is evicted when the limit is reached. With 1,
    /// the active file starts over at each rollover.
    #[arg(long, default_value_t = 10)]
    pub max_files: u32,

    /// Override compression codec selected by file extension.
    #[arg(long, value_enum)]
    pub compress: Option<RecordCompression>,
}

impl RecordArgs {
    /// Parse `--include` into a [`SnapshotIncludes`] flag set. Shares
    /// exactly the same semantics as [`SnapshotArgs::includes`] so the
    /// `record` and `snapshot` subcommands stay in sync.
    pub fn includes(&self) -> Result<SnapshotIncludes, String> {
        let mut set = SnapshotIncludes::default();
        for raw in &self.include {
            let name = raw.trim().to_ascii_lowercase();
            match name.as_str() {
                "" => continue,
                "gpu" => set.gpu = true,
                "cpu" => set.cpu = true,
                "memory" => set.memory = true,
                "chassis" => set.chassis = true,
                "process" | "processes" => set.process = true,
                other => {
                    return Err(format!(
                        "unknown --include section `{other}` (valid: gpu, cpu, memory, chassis, process)"
                    ));
                }
            }
        }
        Ok(set)
    }
}

/// Arguments for the `doctor` subcommand.
#[derive(Parser, Clone, Debug)]
pub struct DoctorArgs {
    /// Emit a machine-readable JSON report instead of the human-readable
    /// text output. The JSON schema is versioned via a top-level `schema`
    /// field so consumers can detect incompatible changes.
    #[arg(long)]
    pub json: bool,

    /// Include extra diagnostic detail per check (slow `system_profiler`
    /// on macOS, verbose environment dump in the bundle, etc.).
    #[arg(long)]
    pub verbose: bool,

    /// Write a tar.gz support bundle to this path. The archive contains
    /// `report.txt`, `report.json`, and applicable system context files
    /// (env, uname, lspci, lsmod, dmesg-gpu, version, and macOS-only
    /// `system_profiler SPDisplaysDataType` when `--verbose` is set).
    #[arg(long, value_name = "PATH")]
    pub bundle: Option<PathBuf>,

    /// By default the report and bundle scrub hostnames, IP addresses,
    /// MAC addresses, and local usernames so the output is safe to attach
    /// to public issues. Set this flag to preserve identifiers verbatim.
    #[arg(long)]
    pub include_identifiers: bool,

    /// Opt-in remote endpoints to probe (host, host:port, or a full URL).
    /// Each argument triggers DNS resolution, TCP reachability, latency
    /// measurement, and an HTTP GET against `/metrics` when a URL is
    /// given. May be passed multiple times.
    #[arg(long = "remote-check", value_name = "HOST_OR_URL", num_args = 1..)]
    pub remote_check: Vec<String>,

    /// Skip checks whose ID starts with any of these prefixes. Example:
    /// `--skip nvidia` omits every `nvidia.*` check; `--skip
    /// nvidia.nvml.loadable` omits only that specific one. Comma-separated
    /// values are accepted.
    #[arg(long, value_name = "CHECK_ID", value_delimiter = ',')]
    pub skip: Vec<String>,

    /// Run only checks whose ID starts with any of these prefixes. Takes
    /// precedence over `--skip`. Example: `--only privileges` runs only
    /// the privileges group. Comma-separated values are accepted.
    #[arg(long, value_name = "CHECK_ID", value_delimiter = ',')]
    pub only: Vec<String>,
}

/// Render the runtime "Configuration file" help block. Resolved at
/// invocation time because the canonical path embeds `$HOME` /
/// `$XDG_CONFIG_HOME` / `%APPDATA%`, which are user-specific and not
/// known at compile time. Issue #213.
///
/// Shape (intentionally short — `after_help` is shown for both `-h` and
/// `--help`, so we keep it scannable):
///
/// ```text
/// Configuration file:
///   Optional TOML file. Precedence: CLI flags > env vars > config file > built-in defaults.
///   Active path (this platform):
///     <resolved-path>   (active | not found | ignored: <reason>)
///   Also searched:
///     <other-candidate>   (active | not found | ignored: <reason>)
///   Inspect:  all-smi config path   Init:  all-smi config init   Print merged:  all-smi config print
///   Override path with --config <PATH>.
/// ```
///
/// The "Also searched" block lists every candidate other than the active
/// one, so a platform with a machine-wide path (Linux
/// `/etc/all-smi/config.toml`, issue #309) surfaces it without a separate
/// `config path` invocation. It is omitted when there is nothing else to
/// show, which keeps the block short on platforms with a single
/// candidate.
pub fn config_help_block() -> String {
    let resolved = paths::active_config_path();
    let line = paths::format_discovered_path(resolved.as_deref());

    let others: String = paths::candidate_config_paths()
        .iter()
        .filter(|p| Some(p.as_path()) != resolved.as_deref())
        .map(|p| format!("\n    {}", paths::format_discovered_path(Some(p))))
        .collect();
    let also = if others.is_empty() {
        String::new()
    } else {
        format!("\n  Also searched:{others}")
    };

    format!(
        "Configuration file:\n  \
        Optional TOML file. Precedence: CLI flags > env vars > config file > built-in defaults.\n  \
        Active path (this platform):\n    \
        {line}{also}\n  \
        Inspect:  all-smi config path   Init:  all-smi config init   Print merged:  all-smi config print\n  \
        Override path with --config <PATH>."
    )
}

/// Build the top-level [`clap::Command`] with the runtime-composed
/// `after_help` text injected. Callers should parse via
/// `Cli::from_arg_matches(&Self::build_command_with_runtime_help().get_matches())`
/// rather than `Cli::parse()` so the dynamic Configuration file block
/// reaches `--help` output.
pub fn build_command_with_runtime_help() -> clap::Command {
    let config_block = config_help_block();
    let after = format!("{config_block}\n\n{ENERGY_HELP}");
    Cli::command().after_help(after)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hide_storage_defaults_to_false_for_local_and_view() {
        let local = Cli::try_parse_from(["all-smi", "local"]).expect("parse local");
        let Commands::Local(local) = local.command.expect("local command") else {
            panic!("expected local command");
        };
        assert!(!local.hide_storage);

        let view = Cli::try_parse_from(["all-smi", "view"]).expect("parse view");
        let Commands::View(view) = view.command.expect("view command") else {
            panic!("expected view command");
        };
        assert!(!view.hide_storage);
    }

    #[test]
    fn hide_storage_flag_is_available_for_local_and_view() {
        let local =
            Cli::try_parse_from(["all-smi", "local", "--hide-storage"]).expect("parse local flag");
        let Commands::Local(local) = local.command.expect("local command") else {
            panic!("expected local command");
        };
        assert!(local.hide_storage);

        let view =
            Cli::try_parse_from(["all-smi", "view", "--hide-storage"]).expect("parse view flag");
        let Commands::View(view) = view.command.expect("view command") else {
            panic!("expected view command");
        };
        assert!(view.hide_storage);
    }

    /// Issue #572: an interval the collection loop cannot keep is a usage
    /// error, not a busy loop or a monitor that never updates.
    #[test]
    fn an_interval_outside_the_range_is_a_usage_error() {
        for mode in ["api", "local", "view"] {
            for bad in ["0", "3601", "18446744073709551615"] {
                let err = Cli::try_parse_from(["all-smi", mode, "--interval", bad])
                    .err()
                    .unwrap_or_else(|| panic!("{mode} --interval {bad} must be refused"));
                assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
                assert_eq!(err.exit_code(), 2);
            }
            for good in ["1", "3600"] {
                assert!(Cli::try_parse_from(["all-smi", mode, "--interval", good]).is_ok());
            }
        }
    }

    #[test]
    fn local_and_view_help_describe_hide_storage() {
        let mut command = build_command_with_runtime_help();
        for subcommand in ["local", "view"] {
            let help = command
                .find_subcommand_mut(subcommand)
                .expect("monitoring subcommand")
                .render_long_help()
                .to_string();
            assert!(help.contains("--hide-storage"), "{subcommand}: {help}");
            assert!(
                help.contains("continuing to collect storage data"),
                "{subcommand}: {help}"
            );
        }
    }

    #[test]
    fn snapshot_includes_is_empty_when_all_false() {
        let inc = SnapshotIncludes::default();
        assert!(inc.is_empty());
    }

    #[test]
    fn snapshot_includes_not_empty_when_one_set() {
        let inc = SnapshotIncludes {
            gpu: true,
            ..Default::default()
        };
        assert!(!inc.is_empty());
    }

    #[test]
    fn snapshot_args_includes_rejects_unknown_section() {
        let args = SnapshotArgs {
            format: SnapshotFormat::Json,
            pretty: None,
            include: vec!["gpu".to_string(), "unknown_section".to_string()],
            query: Vec::new(),
            samples: 1,
            interval: 0,
            timeout_ms: 5_000,
            output: None,
        };
        let result = args.includes();
        assert!(result.is_err());
        let msg = result.unwrap_err();
        assert!(
            msg.contains("unknown_section"),
            "error must name the unknown section, got: {msg}"
        );
    }

    #[test]
    fn snapshot_args_includes_accepts_process_alias() {
        // Both "process" and "processes" are valid include names.
        let args = SnapshotArgs {
            format: SnapshotFormat::Json,
            pretty: None,
            include: vec!["processes".to_string(), "disk".to_string()],
            query: Vec::new(),
            samples: 1,
            interval: 0,
            timeout_ms: 5_000,
            output: None,
        };
        let result = args
            .includes()
            .expect("process/disk aliases should be accepted");
        assert!(result.process);
        assert!(result.storage);
    }

    #[test]
    fn snapshot_format_display() {
        assert_eq!(SnapshotFormat::Json.to_string(), "json");
        assert_eq!(SnapshotFormat::Csv.to_string(), "csv");
        assert_eq!(SnapshotFormat::Prometheus.to_string(), "prometheus");
    }

    // ---- Issue #213: help output exposes the active config path. ----

    /// The runtime-built command must surface the new "Configuration
    /// file" block in `--help`, plus the existing Energy Session block.
    /// Regression guard: nobody can drop the runtime `after_help`
    /// injection without breaking this test.
    #[test]
    fn help_text_contains_config_and_energy_blocks() {
        let mut cmd = build_command_with_runtime_help();
        let help = cmd.render_help().to_string();
        assert!(
            help.contains("Configuration file:"),
            "help must contain the Configuration file block, got:\n{help}"
        );
        assert!(
            help.contains("Active path (this platform):"),
            "help must label the active path, got:\n{help}"
        );
        assert!(
            help.contains("all-smi config path"),
            "help must point at `all-smi config path`, got:\n{help}"
        );
        assert!(
            help.contains("Energy Session"),
            "existing Energy Session block must still render, got:\n{help}"
        );
    }

    /// The `--config` flag's own docstring must no longer redirect users
    /// to a side-effecting command (`config init`); it points at the
    /// read-only `config path` or the inline block.
    #[test]
    fn config_flag_help_no_longer_only_points_at_init() {
        let mut cmd = build_command_with_runtime_help();
        let help = cmd.render_help().to_string();
        // The new wording mentions `config path` somewhere in the help
        // surface (either in the flag doc or the Configuration block).
        assert!(
            help.contains("config path"),
            "help should mention `config path`, got:\n{help}"
        );
    }

    /// Every candidate other than the active one must appear in the
    /// help block. Issue #309 added the Linux machine-wide candidate,
    /// which would otherwise be invisible to anyone who never runs
    /// `all-smi config path`.
    #[test]
    fn config_help_block_lists_the_non_active_candidates() {
        let block = config_help_block();
        let active = paths::active_config_path();
        let others: Vec<_> = paths::candidate_config_paths()
            .into_iter()
            .filter(|p| Some(p.as_path()) != active.as_deref())
            .collect();

        if others.is_empty() {
            assert!(
                !block.contains("Also searched"),
                "with a single candidate the block must stay short, got:\n{block}"
            );
        } else {
            assert!(
                block.contains("Also searched"),
                "extra candidates must be labelled, got:\n{block}"
            );
            for p in others {
                assert!(
                    block.contains(&p.display().to_string()),
                    "candidate {} missing from the help block:\n{block}",
                    p.display()
                );
            }
        }
    }

    /// The `service` subcommand must be reachable from the shipped
    /// binary, not just defined. Regression guard for the wiring in
    /// `main.rs` and the `Commands` enum (issue #309).
    #[test]
    fn service_subcommand_is_registered() {
        let cmd = build_command_with_runtime_help();
        let service = cmd
            .get_subcommands()
            .find(|s| s.get_name() == "service")
            .expect("`all-smi service` must be a registered subcommand");

        let mut actions: Vec<_> = service
            .get_subcommands()
            .map(|s| s.get_name().to_string())
            .filter(|n| n != "help")
            .collect();
        actions.sort();
        assert_eq!(
            actions,
            vec![
                "install",
                "restart",
                "run",
                "start",
                "status",
                "stop",
                "uninstall"
            ],
            "the service subcommand set is a cross-platform contract (#310, #311)"
        );

        // `run` is the Windows Service Control Manager entry point
        // (issue #311), not an operator-facing action, so it must stay
        // out of `--help` on every platform. The rest must stay visible.
        for action in service.get_subcommands() {
            let name = action.get_name();
            let hidden = action.is_hide_set();
            match name {
                "run" => assert!(hidden, "`service run` must remain hidden from --help"),
                "help" => {}
                other => assert!(!hidden, "`service {other}` must stay visible in --help"),
            }
        }
    }

    #[test]
    fn remote_host_help_documents_space_and_comma_separators() {
        let mut command = build_command_with_runtime_help();
        for subcommand in ["view", "record"] {
            let help = command
                .find_subcommand_mut(subcommand)
                .expect("remote-capable subcommand must exist")
                .render_long_help()
                .to_string();
            assert!(
                help.contains("spaces and/or commas"),
                "{subcommand} help must document both host separators:\n{help}"
            );
        }
    }

    /// The flag spellings are part of the same contract as the
    /// subcommand names; the macOS and Windows backends are written
    /// against them.
    #[test]
    fn service_flags_match_the_documented_contract() {
        let cmd = build_command_with_runtime_help();
        let service = cmd
            .get_subcommands()
            .find(|s| s.get_name() == "service")
            .expect("service subcommand");

        let flags = |name: &str| -> Vec<String> {
            service
                .get_subcommands()
                .find(|s| s.get_name() == name)
                .unwrap_or_else(|| panic!("`service {name}` must exist"))
                .get_arguments()
                .filter_map(|a| a.get_long().map(str::to_string))
                .filter(|l| l != "help" && l != "config")
                .collect()
        };

        for expected in [
            "user",
            "service-user",
            "now",
            "force",
            "allow-untrusted-path",
        ] {
            assert!(
                flags("install").iter().any(|f| f == expected),
                "`service install` must accept --{expected}, got: {:?}",
                flags("install")
            );
        }
        for action in ["start", "stop", "restart"] {
            assert_eq!(flags(action), vec!["user".to_string()], "action: {action}");
        }
        assert!(flags("uninstall").iter().any(|f| f == "user"));
        for expected in ["user", "json"] {
            assert!(
                flags("status").iter().any(|f| f == expected),
                "`service status` must accept --{expected}"
            );
        }
    }

    #[test]
    fn service_help_mentions_all_supported_backends_and_user_scope() {
        let mut cmd = build_command_with_runtime_help();
        let service = cmd
            .find_subcommand_mut("service")
            .expect("service subcommand");
        let help = service.render_long_help().to_string();

        assert!(
            help.contains("Linux (systemd), macOS (launchd), and Windows (Service Control"),
            "service help must list Linux, macOS, and Windows support, got:\n{help}"
        );
        assert!(
            help.contains("On Linux and macOS, the system scope requires root"),
            "service help must keep root wording scoped to Linux and macOS, got:\n{help}"
        );
        assert!(
            help.contains("`--user` applies to Linux and macOS"),
            "service help must describe where --user applies, got:\n{help}"
        );
        assert!(
            !help.contains("tracked separately"),
            "service help must not claim launchd is still pending, got:\n{help}"
        );
    }

    /// `config_help_block()` must annotate the resolved path with an
    /// existence marker — either `(active)` when present or
    /// `(not found)` when absent. Without a marker the user cannot
    /// tell from `--help` whether the file is there.
    #[test]
    fn config_help_block_carries_existence_marker() {
        let block = config_help_block();
        assert!(
            block.contains("(active)")
                || block.contains("(not found)")
                || block.contains("no config path"),
            "config_help_block must carry an existence marker, got:\n{block}"
        );
    }
}
