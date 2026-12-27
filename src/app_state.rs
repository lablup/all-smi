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

use crate::common::config::{AlertConfig, EnergyConfig};
use crate::common::config_file::DisplaySettings;
use crate::device::{
    ChassisInfo, CpuInfo, GpuInfo, MemoryInfo, MigGpuInfo, ProcessInfo, VgpuHostInfo,
};
use crate::metrics::energy::{EnergyAccountant, MAX_DEVICES};
use crate::metrics::energy_wal::WalReplayIndex;
use crate::network::metrics_parser::ParsedProcessRow;
use crate::parsing::sanitize::{MAX_TEXT_BYTES, sanitize_text_in_place};
use crate::storage::info::StorageInfo;
use crate::ui::aggregation::user::{UserAggregationResult, UserSortKey};
use crate::ui::alerts::{AlertTransition, Alerter};
use crate::ui::filter_dsl::Expr as FilterExpr;
use crate::ui::notification::NotificationManager;
use crate::ui::topology::TopologyViewMode;
use crate::utils::RuntimeEnvironment;
use crate::utils::units::compare_readings;
use std::cmp::Ordering;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Input mode for the `/` filter bar.
///
/// The UI loop routes keyboard events differently depending on this state:
/// - `Idle`: normal navigation/quit keys.
/// - `Editing`: every printable key goes into `filter_buffer`, most hotkeys
///   become literal text (e.g. `q` does not quit), and `Enter`/`ESC`
///   commit/clear the query.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FilterInputMode {
    #[default]
    Idle,
    Editing,
}

/// Maximum number of previous queries kept for `Ctrl-R` recall.
pub const FILTER_RECENT_MAX: usize = 5;

/// Maximum number of alert transitions retained in the in-memory ring
/// buffer. Fixed by the issue's acceptance criteria.
pub const ALERT_HISTORY_MAX: usize = 50;

/// Playback control block for `view --replay` (issue #187).
///
/// Separate struct so live-mode callers can treat `AppState::replay` as a
/// simple `Option<ReplayState>`: when it is `None` replay keybindings are
/// inert and the status bar draws the usual hotkey strip. When `Some`,
/// the event handler accepts SPACE/`[`/`]`/`+`/`-`/`j`/`k`/`g`/`L` and
/// the ReplayDriver thread consumes the `pending_seek`/`pending_step`
/// commands it stashes here.
#[derive(Clone, Debug)]
pub struct ReplayState {
    pub paused: bool,
    pub speed: f32,
    /// Sequence number of the currently-displayed data frame (0-based).
    pub current_seq: u64,
    /// Total data frames materialized so far. Lower bound until EOF.
    pub total_frames: u64,
    /// Elapsed time from frame 0 to the currently-displayed frame.
    pub elapsed: Duration,
    /// Whether the end of the stream has been reached.
    pub at_eof: bool,
    /// Whether the `L` loop toggle is active.
    pub replay_loop: bool,
    /// Absolute seek requested by the event handler (from frame 0).
    /// Consumed by the ReplayDriver on its next tick.
    pub pending_seek: Option<Duration>,
    /// Relative step requested by `]` / `[`. `+1` = one frame forward,
    /// `-1` = one frame back.
    pub pending_step: Option<i32>,
    /// Whether the `g <HH:MM:SS> Enter` timecode editor is open.
    pub timecode_input_mode: bool,
    /// Partial timecode buffer while the editor is open.
    pub timecode_buffer: String,
    /// Parse error shown inline in the status bar when the editor commits
    /// an invalid timecode.
    pub timecode_error: Option<String>,
}

impl ReplayState {
    /// Discrete speed ladder for the `+` / `-` controls.
    pub const SPEED_LADDER: &'static [f32] = &[0.25, 0.5, 1.0, 2.0, 4.0, 8.0];

    /// Cycle speed up (`+`) or down (`-`) through the ladder. Picks the
    /// nearest-then-next step so off-ladder starting speeds still
    /// progress.
    pub fn cycle_speed(&mut self, up: bool) {
        let current = self.speed;
        // Find current index (nearest match).
        let mut best_idx = 0usize;
        let mut best_delta = f32::INFINITY;
        for (i, s) in Self::SPEED_LADDER.iter().enumerate() {
            let d = (s - current).abs();
            if d < best_delta {
                best_delta = d;
                best_idx = i;
            }
        }
        let new_idx = if up {
            (best_idx + 1).min(Self::SPEED_LADDER.len() - 1)
        } else {
            best_idx.saturating_sub(1)
        };
        self.speed = Self::SPEED_LADDER[new_idx];
    }
}

#[derive(Clone, Debug)]
pub struct ConnectionStatus {
    pub host_id: String, // This is the server address key (e.g., "localhost:10001")
    pub url: String,
    pub actual_hostname: Option<String>, // The real hostname from API (e.g., "node-0001")
    pub is_connected: bool,
    pub last_successful_connection: Option<Instant>,
    pub consecutive_failures: u32,
    pub last_error: Option<String>,
    pub last_update: Instant,
    /// Short transport tag rendered as a TUI chip next to the tab label.
    /// Populated by the SSH strategy (`native`, `nvidia-smi`, `rocm-smi`,
    /// `unsupported`) and by the HTTP scraper (`http`). `None` means
    /// "not applicable" (local mode, replay mode).
    pub transport_chip: Option<String>,
    /// Short connection-state tag (`connecting`, `connected`,
    /// `auth-failed`, `host-key-rejected`, `no-key`, `insecure-auth`,
    /// `timeout`, `backing-off`, `disconnected`). Used by the TUI to
    /// render a per-host status chip. `None` when the status has not
    /// yet been set.
    pub connection_state: Option<String>,
}

impl ConnectionStatus {
    pub fn new(host_id: String, url: String) -> Self {
        Self {
            host_id,
            url,
            actual_hostname: None,
            is_connected: false,
            last_successful_connection: None,
            consecutive_failures: 0,
            last_error: None,
            last_update: Instant::now(),
            transport_chip: None,
            connection_state: None,
        }
    }

    pub fn mark_success(&mut self) {
        self.is_connected = true;
        self.last_successful_connection = Some(Instant::now());
        self.consecutive_failures = 0;
        self.last_error = None;
        self.last_update = Instant::now();
        self.connection_state = Some("connected".to_string());
    }

    /// Record a failed collection. `error` can quote remote output (command
    /// stderr, a rejected line), so it is sanitized here for every transport.
    pub fn mark_failure(&mut self, mut error: String) {
        sanitize_text_in_place(&mut error, MAX_TEXT_BYTES);
        self.is_connected = false;
        self.consecutive_failures += 1;
        self.last_error = Some(error);
        self.last_update = Instant::now();
        // Classify the error into a compact state chip. The error
        // messages the SSH client produces carry the chip label as
        // the prefix — parse it out rather than re-deriving. The HTTP
        // scraper uses the same convention for `timeout`, for
        // `backing-off` (a host skipped after repeated failures, #500), and
        // for `insecure-auth` (a host the token must not be sent to, #576).
        let error = self.last_error.as_deref().unwrap_or("");
        let chip = if error.starts_with("auth-failed") {
            "auth-failed"
        } else if error.starts_with("timeout") {
            "timeout"
        } else if error.starts_with("host-key-rejected") {
            "host-key-rejected"
        } else if error.starts_with("no-key") {
            "no-key"
        } else if error.starts_with("insecure-auth") {
            "insecure-auth"
        } else if error.starts_with("backing-off") {
            "backing-off"
        } else {
            "disconnected"
        };
        self.connection_state = Some(chip.to_string());
    }

    pub fn is_recently_failed(&self) -> bool {
        !self.is_connected && self.last_update.elapsed() < Duration::from_secs(30)
    }

    pub fn connection_duration(&self) -> Option<Duration> {
        self.last_successful_connection.map(|t| t.elapsed())
    }
}

/// In-tab navigation state for the cluster-wide Users tab (issue #189).
///
/// Kept in its own struct so the `AppState` field can be `Default`-
/// constructed and so the rendering path can pass `&UsersTabState`
/// without cloning the whole app state.
#[derive(Clone, Debug)]
pub struct UsersTabState {
    pub sort: UserSortKey,
    /// Index into the rendered user rows (filter-aware).  Reset to 0
    /// whenever the filter toggles or the underlying aggregation
    /// changes shape.
    pub selected_row: usize,
    /// When `Some`, the drill-down view is open and these are the
    /// coordinates of the highlighted user / host.  `drill_host = None`
    /// means the intermediate per-host breakdown; `drill_host =
    /// Some(_)` means the per-process view on that host.
    pub drill_user: Option<String>,
    pub drill_host: Option<String>,
    /// Hide system accounts (root, uid < 1000).  Defaults to true to
    /// keep the table legible on shared clusters.
    pub filter_sys: bool,
    /// Last toast shown when the operator hits `e` to export CSV.
    pub last_export_path: Option<String>,
    /// Last export error shown in the notification bar.
    pub last_export_error: Option<String>,
}

impl Default for UsersTabState {
    fn default() -> Self {
        Self {
            sort: UserSortKey::User,
            selected_row: 0,
            drill_user: None,
            drill_host: None,
            filter_sys: true,
            last_export_path: None,
            last_export_error: None,
        }
    }
}

/// Memoised aggregation result keyed against
/// [`AppState::collector_data_version`].
///
/// The top-level table + drill-down derive from the same pure
/// [`UserAggregationResult`]; caching by *collector* version means
/// typing a sort / filter / drill hotkey — all of which bump the
/// broader `data_version` counter so the render loop wakes up — does
/// NOT re-group the 5 000-row cluster.  Only a real data push from a
/// collector (which calls [`AppState::mark_collector_data_changed`])
/// invalidates this cache.
#[derive(Clone, Debug, Default)]
pub struct UsersAggregationCache {
    /// Collector data version the cached result was built against.
    /// `None` on cold startup before any aggregation has been
    /// performed.
    pub data_version: Option<u64>,
    /// Shared so the render snapshot and the key handlers take a
    /// pointer copy instead of cloning every `UserAggregate`.
    pub result: Arc<UserAggregationResult>,
    /// `(collector_data_version, sort, filter_sys)` the visible order
    /// below was computed for.
    pub order_key: Option<(u64, UserSortKey, bool)>,
    /// Indices into `result.users` in display order. See
    /// [`AppState::users_visible_order`].
    pub visible_order: Arc<[usize]>,
}

#[derive(Clone)]
pub struct AppState {
    pub gpu_info: Vec<GpuInfo>,
    pub cpu_info: Vec<CpuInfo>,
    pub memory_info: Vec<MemoryInfo>,
    pub process_info: Vec<ProcessInfo>,
    pub chassis_info: Vec<ChassisInfo>,
    /// Per-GPU vGPU host info for NVIDIA vGPU-enabled hosts.
    /// Empty on bare-metal or non-NVIDIA systems.
    pub vgpu_info: Vec<VgpuHostInfo>,
    /// Per-GPU MIG host info for NVIDIA MIG-enabled hosts (A100/A30/H100/H200).
    /// Empty on consumer cards, pre-Ampere datacenter GPUs, and non-MIG hosts.
    pub mig_info: Vec<MigGpuInfo>,
    pub selected_process_index: usize,
    pub start_index: usize,
    pub sort_criteria: SortCriteria,
    pub sort_direction: SortDirection,
    pub loading: bool,
    pub startup_status_lines: Vec<String>,
    pub tabs: Vec<String>,
    pub current_tab: usize,
    pub gpu_scroll_offset: usize,
    pub storage_scroll_offset: usize,
    pub tab_scroll_offset: usize,
    pub process_horizontal_scroll_offset: usize,
    /// Number of frames drawn so far. Drives the marquee (see
    /// [`crate::ui::text::marquee_offset`]), the loading bar and the LED
    /// grid page rotation, so it advances once per drawn frame only.
    pub frame_counter: u64,
    pub storage_info: Vec<StorageInfo>,
    pub show_help: bool,
    pub utilization_history: VecDeque<f64>,
    pub memory_history: VecDeque<f64>,
    pub temperature_history: VecDeque<f64>,
    pub package_power_history: VecDeque<f64>,
    pub ane_power_history: VecDeque<f64>,
    /// Mean DLA utilization (%) across GPU rows that carry a DLA (Jetson,
    /// RTX Spark N1X NPU; issue #459).
    pub dla_utilization_history: VecDeque<f64>,
    pub cpu_utilization_history: VecDeque<f64>,
    pub system_memory_history: VecDeque<f64>,
    pub cpu_temperature_history: VecDeque<f64>,
    pub notifications: NotificationManager,
    pub nvml_notification_shown: bool,
    #[cfg(target_os = "linux")]
    pub tenstorrent_notification_shown: bool,
    #[cfg(target_os = "linux")]
    pub tpu_notification_shown: bool,
    // Connection status tracking for remote mode
    pub connection_status: HashMap<String, ConnectionStatus>,
    pub known_hosts: Vec<String>,
    /// Reverse lookup: actual_hostname -> host_id.
    ///
    /// The keys are names the remote hosts report for themselves, so one host
    /// can claim another's. Do not use this map to select a connection
    /// status: look up `connection_status` by the configured host instead.
    pub hostname_to_host_id: HashMap<String, String>,
    // Mode tracking - true for local monitoring, false for remote monitoring
    pub is_local_mode: bool,
    // Runtime environment (container/VM) information
    pub runtime_environment: RuntimeEnvironment,
    /// Version counter that increments whenever anything affecting the
    /// rendered frame changes (UI-only toggles *and* data arrival). The
    /// UI loop keys its dirty detection off this counter.
    pub data_version: u64,
    /// Version counter that increments only when collectors push new
    /// data into the app state (local / remote / replay). UI-only
    /// toggles (sort, drill-down, filter) do NOT bump this counter, so
    /// caches keyed on `collector_data_version` survive a sort/filter
    /// keypress and only rebuild when the underlying dataset changes.
    ///
    /// Separating the two counters avoids the cache-thrash regression
    /// where typing a Users-tab sort hotkey re-ran the whole cluster-
    /// wide aggregation on every keystroke.
    pub collector_data_version: u64,
    /// Version counter of the collections a frame copies
    /// (`view::render_snapshot::HeavySnapshot`). It moves with every
    /// collector update and with the few other writes to those fields, but
    /// not on UI-only changes, so a keypress does not copy them again.
    pub heavy_version: u64,
    /// Filter to show only GPU processes (processes with used_memory > 0)
    pub gpu_filter_enabled: bool,
    /// Actual number of visible process rows in the last rendered frame.
    /// Updated by the renderer so the event handler can scroll correctly.
    pub visible_process_rows: usize,
    /// Compiled filter expression (issue #186). `None` means no filter is
    /// active — all rows render at full strength.
    pub filter_query: Option<FilterExpr>,
    /// Current filter input. While [`FilterInputMode::Editing`] is active,
    /// this holds the raw text the operator is typing; otherwise it
    /// mirrors the committed query (or is empty).
    pub filter_buffer: String,
    /// Input mode for the filter bar. See [`FilterInputMode`].
    pub filter_input_mode: FilterInputMode,
    /// Most recent successful queries for `Ctrl-R` recall (newest first).
    pub filter_recent: VecDeque<String>,
    /// Index into [`Self::filter_recent`] selected by the most recent
    /// `Ctrl-R` press. `None` while no recall cycle is in progress.
    pub filter_recall_index: Option<usize>,
    /// Inline parse error shown on the filter bar when the operator types
    /// an invalid query. Cleared on next keystroke or ESC.
    pub filter_error: Option<String>,
    /// Counter for the live-preview matched-rows display.
    pub filter_preview_count: Option<(usize, usize)>,
    /// When true, non-matching rows are hidden rather than dimmed. Future
    /// config-file toggle; defaults to "dim".
    pub filter_hide_nonmatching: bool,
    /// Threshold-alert state machine. Re-evaluated once per collection
    /// tick inside the UI loop.
    pub alerter: Alerter,
    /// Ring buffer of the last [`ALERT_HISTORY_MAX`] transitions for the
    /// `A` panel. Newest first.
    pub alert_history: VecDeque<AlertTransition>,
    /// When true, render the alert history panel instead of the main
    /// device area.
    pub alert_panel_open: bool,
    /// Playback state for `view --replay`. `None` in live modes. When
    /// `Some`, the event handler routes replay-mode keys (SPACE, `]`/`[`,
    /// `+`/`-`, `j`/`k`, `g`, `L`) to the embedded [`ReplayState`] and
    /// the status bar draws the `REPLAY | ts/total | speed | state`
    /// indicator instead of the normal hotkey strip.
    pub replay: Option<ReplayState>,
    /// Per-process rows parsed from the remote `all_smi_process_*`
    /// metric families (issue #189).  Populated by the remote collector
    /// and consumed by the Users tab.  Empty in local mode — local
    /// process data lives in `process_info` with richer fields.
    pub remote_process_info: Vec<ParsedProcessRow>,
    /// In-tab UI state for the cluster-wide Users tab (issue #189).
    pub users_tab_state: UsersTabState,
    /// Cached aggregation keyed by `data_version`.  Rebuilt only when
    /// the version differs; sort/filter toggles re-use the cached
    /// vector so keypresses stay sub-millisecond on 100-node clusters.
    pub users_aggregation_cache: UsersAggregationCache,
    /// Render mode selected by the Topology tab's `M` toggle (issue #190).
    /// Defaults to [`TopologyViewMode::Graph`].
    pub topology_view_mode: TopologyViewMode,
    /// Name of the host tab that was last active when the operator either
    /// jumped to the Topology tab (via `T`) or navigated to Topology using
    /// the arrow keys. Used by the renderer so the Topology view tracks the
    /// operator's selection instead of always falling through to the first
    /// host. Cleared by the remote/replay tab updaters when the stashed
    /// host is no longer present (e.g. disconnected).
    pub topology_last_host_tab: Option<String>,
    /// Energy accounting state (issue #191).  Collectors feed power
    /// samples into
    /// `energy.integrator_mut().record_sample(...)` each cycle; the
    /// Prometheus exporter and the chassis / energy renderers read
    /// back the cumulative Joule counters.
    pub energy: EnergyAccountant,
    /// Runtime-resolved energy configuration. Defaults plus env-var
    /// overrides; the TOML config file loader (companion issue #192)
    /// will layer on top of this field.
    pub energy_config: EnergyConfig,
    /// WAL replay index populated once at startup. Each first-sample
    /// arrival in the aggregator consults this and, on a hash match,
    /// seeds the integrator's lifetime counter so Prometheus stays
    /// monotonic across restarts.
    pub energy_wal_replay: WalReplayIndex,
    /// A flush task writes the energy totals to the WAL (api mode only).
    /// It then also evicts idle devices, because it can keep their totals.
    /// Otherwise the collectors evict them.
    pub energy_wal_persisting: bool,
    /// The Prometheus exposition served by `/metrics` in api mode,
    /// rendered once per collection tick by the collection loop instead of
    /// once per scrape (issue #503). Starts as the not-ready render
    /// (`all_smi_up 0` plus build info), so the endpoint is never
    /// byte-empty before the first tick (issue #324). Unused by the TUI
    /// modes.
    pub metrics_body: axum::body::Bytes,
    /// Resolved `[display]` config (color scheme / gauge style / LED
    /// grid toggle) from the merged `Settings`. Renderers consult this
    /// to decide whether to draw the LED grid, which glyph set the
    /// gauge uses, and which palette to use. Defaults match the
    /// `Settings::default()` values so renderers stay consistent with
    /// pre-config-file behaviour when no config is loaded.
    pub display_config: DisplaySettings,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum SortCriteria {
    // Process sorting (local mode only)
    Pid,            // Process ID
    User,           // User name
    Priority,       // Process priority (PRI)
    Nice,           // Nice value
    VirtualMemory,  // Virtual memory (VIRT)
    ResidentMemory, // Resident memory (RES)
    State,          // Process state
    CpuPercent,     // CPU usage percentage
    MemoryPercent,  // Memory usage percentage (was Memory)
    GpuPercent,     // GPU usage percentage
    GpuMemoryUsage, // GPU memory usage
    CpuTime,        // CPU time (TIME+)
    Command,        // Command line
    // GPU sorting (both local and remote modes)
    Default,     // Hostname then index (current behavior)
    Utilization, // GPU utilization
    GpuMemory,   // GPU memory usage
    Power,       // Power consumption
    Temperature, // Temperature
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SortDirection {
    Ascending,
    Descending,
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

impl AppState {
    pub fn new() -> Self {
        Self::with_energy_config(&EnergyConfig::default().with_env_overrides())
    }

    /// Construct an `AppState` whose [`EnergyAccountant`] is configured
    /// from `energy_config`. The integrator's `gap_interpolate` window
    /// is derived from `energy_config.gap_interpolate_seconds` so the
    /// TOML-file value actually takes effect — without this
    /// constructor, callers that overwrote `AppState::energy_config`
    /// after `AppState::new()` left the integrator bound to the
    /// compiled default window and the config key was silently
    /// ignored.
    pub fn with_energy_config(energy_config: &EnergyConfig) -> Self {
        let energy_config = energy_config.clone();
        let energy = EnergyAccountant::new(std::time::Duration::from_secs(
            energy_config.gap_interpolate_seconds,
        ));
        let mut state = AppState {
            gpu_info: Vec::new(),
            cpu_info: Vec::new(),
            memory_info: Vec::new(),
            process_info: Vec::new(),
            chassis_info: Vec::new(),
            vgpu_info: Vec::new(),
            mig_info: Vec::new(),
            selected_process_index: 0,
            start_index: 0,
            sort_criteria: SortCriteria::Default,
            sort_direction: SortDirection::Descending,
            loading: true,
            startup_status_lines: Vec::new(),
            tabs: vec![
                "All".to_string(),
                "GPU".to_string(),
                "Storage".to_string(),
                "Process".to_string(),
            ],
            current_tab: 0,
            gpu_scroll_offset: 0,
            storage_scroll_offset: 0,
            tab_scroll_offset: 0,
            process_horizontal_scroll_offset: 0,
            frame_counter: 0,
            storage_info: Vec::new(),
            show_help: false,
            utilization_history: VecDeque::new(),
            memory_history: VecDeque::new(),
            temperature_history: VecDeque::new(),
            package_power_history: VecDeque::new(),
            ane_power_history: VecDeque::new(),
            dla_utilization_history: VecDeque::new(),
            cpu_utilization_history: VecDeque::new(),
            system_memory_history: VecDeque::new(),
            cpu_temperature_history: VecDeque::new(),
            notifications: NotificationManager::new(),
            nvml_notification_shown: false,
            #[cfg(target_os = "linux")]
            tenstorrent_notification_shown: false,
            #[cfg(target_os = "linux")]
            tpu_notification_shown: false,
            // Connection status tracking for remote mode
            connection_status: HashMap::new(),
            known_hosts: Vec::new(),
            hostname_to_host_id: HashMap::new(),
            is_local_mode: true, // Default to local mode
            runtime_environment: RuntimeEnvironment::default(),
            data_version: 0,
            collector_data_version: 0,
            heavy_version: 0,
            gpu_filter_enabled: false, // GPU filter disabled by default
            visible_process_rows: 0,
            filter_query: None,
            filter_buffer: String::new(),
            filter_input_mode: FilterInputMode::Idle,
            filter_recent: VecDeque::with_capacity(FILTER_RECENT_MAX),
            filter_recall_index: None,
            filter_error: None,
            filter_preview_count: None,
            filter_hide_nonmatching: false,
            alerter: Alerter::new(AlertConfig::default()),
            alert_history: VecDeque::with_capacity(ALERT_HISTORY_MAX),
            alert_panel_open: false,
            replay: None,
            remote_process_info: Vec::new(),
            users_tab_state: UsersTabState::default(),
            users_aggregation_cache: UsersAggregationCache::default(),
            topology_view_mode: TopologyViewMode::default(),
            topology_last_host_tab: None,
            energy,
            energy_config,
            energy_wal_replay: WalReplayIndex::default(),
            energy_wal_persisting: false,
            metrics_body: axum::body::Bytes::new(),
            display_config: DisplaySettings {
                color_scheme: "default".to_string(),
                gauge_style: "blocks".to_string(),
                show_led_grid: true,
            },
        };
        crate::api::handlers::refresh_metrics_body(&mut state);
        state
    }

    /// Helper used by the event handler: push a query onto the
    /// most-recent list, dedupe against the previous entry, and cap at
    /// [`FILTER_RECENT_MAX`].
    pub fn push_recent_filter(&mut self, query: String) {
        if query.trim().is_empty() {
            return;
        }
        // Dedupe consecutive duplicates.
        if self.filter_recent.front().map(|s| s.as_str()) == Some(query.as_str()) {
            return;
        }
        self.filter_recent.push_front(query);
        while self.filter_recent.len() > FILTER_RECENT_MAX {
            self.filter_recent.pop_back();
        }
    }

    /// Helper used by the event handler: append a transition to the ring
    /// buffer while keeping its length at [`ALERT_HISTORY_MAX`].
    pub fn push_alert_transition(&mut self, t: AlertTransition) {
        self.alert_history.push_front(t);
        while self.alert_history.len() > ALERT_HISTORY_MAX {
            self.alert_history.pop_back();
        }
    }

    /// Increment the UI-dirty counter so the render loop wakes up on
    /// the next tick. Use this for purely-presentation changes (sort
    /// toggles, drill-down navigation, filter edits, etc.) that do
    /// **not** introduce new data — those must use
    /// [`Self::mark_collector_data_changed`] so derived caches (e.g.
    /// the Users-tab aggregation) are invalidated, or
    /// [`Self::mark_heavy_changed`].
    pub fn mark_data_changed(&mut self) {
        self.data_version = self.data_version.wrapping_add(1);
    }

    /// [`Self::mark_data_changed`] for a write to a field that
    /// `HeavySnapshot` copies, made outside a collector update: the alerter,
    /// the alert history, or the energy accountant. Without it the frame
    /// keeps showing the old value until the next collection.
    ///
    /// Leaves [`Self::collector_data_version`] alone, because no device or
    /// process data changed.
    pub fn mark_heavy_changed(&mut self) {
        self.mark_data_changed();
        self.heavy_version = self.heavy_version.wrapping_add(1);
    }

    /// For the collectors to call after they fed a cycle's power samples.
    ///
    /// Tells the operator when devices are refused, and evicts idle ones.
    /// Without a flush task there is no WAL to keep the totals in, so they go
    /// with the devices. With one, the flush task evicts.
    pub(crate) fn finish_energy_cycle(&mut self, now: Instant) {
        if self.energy.integrator_mut().take_cap_notice() {
            let _ = self.notifications.warning(format!(
                "Energy: {MAX_DEVICES} devices tracked, the maximum. New ones are not counted \
                 until idle ones are dropped"
            ));
        }
        if !self.energy_wal_persisting {
            self.energy
                .integrator_mut()
                .evict_idle(now, false, |_, _| true);
        }
    }

    /// Just enough devices for an eviction, last seen an hour ago.
    #[cfg(all(test, unix))]
    pub(crate) fn fill_energy_with_idle_devices(&mut self) {
        use crate::metrics::energy::{EVICT_PRESSURE, EnergyKey, IDLE_EVICT_AFTER};
        let then = Instant::now() - IDLE_EVICT_AFTER;
        for i in 0..EVICT_PRESSURE {
            let key = EnergyKey::gpu("host", format!("uuid-{i}"));
            self.energy.integrator_mut().record_sample(key, then, 100.0);
        }
    }

    /// Increment every version counter: the UI dirtiness counter so
    /// the render loop wakes up, [`Self::heavy_version`] so the frame
    /// copies the new data, and [`Self::collector_data_version`]
    /// so caches keyed on the collector version (notably
    /// [`Self::users_aggregation_cache`]) invalidate.
    ///
    /// Collectors call this after replacing `gpu_info` /
    /// `remote_process_info` / etc. Event handlers must NOT call this
    /// — UI-only state changes should route through
    /// [`Self::mark_data_changed`] so typing a sort key does not force
    /// a full cluster-wide re-aggregation.
    pub fn mark_collector_data_changed(&mut self) {
        self.mark_heavy_changed();
        self.collector_data_version = self.collector_data_version.wrapping_add(1);
    }

    /// Return the cached user aggregation, rebuilding it when the
    /// snapshot version has advanced.  Keeps Users-tab keypresses from
    /// re-grouping the cluster.
    ///
    /// The cache is keyed on
    /// [`Self::collector_data_version`] (not [`Self::data_version`]):
    /// a UI-only event like a sort toggle bumps `data_version` but
    /// leaves `collector_data_version` alone, so typing `m`/`u`/`p`
    /// etc. re-uses the aggregation rather than re-grouping 5 000 rows.
    pub fn users_aggregation(&mut self) -> &Arc<UserAggregationResult> {
        use crate::ui::aggregation::user::{GpuForAggregation, HostSnapshot, aggregate_users};

        if self.users_aggregation_cache.data_version == Some(self.collector_data_version) {
            return &self.users_aggregation_cache.result;
        }

        // Resolve the set of connected hosts up front.  The remote
        // connection_status map is keyed by `host_id`; local-mode hosts
        // never populate it, so we treat local mode as "always
        // connected" (is_local_mode short-circuit further down).
        let is_host_connected = |host: &str| -> bool {
            if self.is_local_mode {
                return true;
            }
            self.connection_status
                .get(host)
                .map(|cs| cs.is_connected)
                .unwrap_or(false)
        };

        // Group GPUs + processes by host.  `remote_process_info` drives
        // the host set; a host with GPUs but no processes still shows
        // up as a "silent" entry in the partial-coverage summary
        // because the remote collector feeds every known host into the
        // snapshot regardless of `--processes`.
        let mut per_host: std::collections::BTreeMap<String, HostSnapshot> =
            std::collections::BTreeMap::new();

        // Track the count of GPUs inserted per host so the positional
        // fallback for `gpu_index` produces distinct indices when
        // `detail["index"]` is missing.  Local-mode readers don't
        // populate the `index` detail key, and before this fallback a
        // recorded-local session would collapse every GPU's index to
        // 0 on the Users tab (all per-host breakdowns then aliased
        // onto `gpu_index = 0` regardless of how many physical cards
        // the host has).
        let mut gpu_position_by_host: std::collections::HashMap<String, u32> =
            std::collections::HashMap::new();

        for gpu in &self.gpu_info {
            let host = gpu.host_id.clone();
            let entry = per_host
                .entry(host.clone())
                .or_insert_with(|| HostSnapshot {
                    host: host.clone(),
                    gpus: Vec::new(),
                    processes: Vec::new(),
                    is_connected: is_host_connected(&host),
                });
            let gpu_index = gpu
                .detail
                .get("index")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or_else(|| {
                    // Local-mode readers (and a few remote paths) may
                    // not emit `detail["index"]`.  Fall back to the
                    // positional index within this host so successive
                    // GPUs stay distinguishable on the drill-down.
                    let slot = gpu_position_by_host.entry(host.clone()).or_insert(0);
                    let value = *slot;
                    *slot = slot.saturating_add(1);
                    value
                });
            entry.gpus.push(GpuForAggregation {
                host: host.clone(),
                gpu_index,
                power_watts: gpu.power_consumption,
            });
        }

        for row in &self.remote_process_info {
            let host = row.host.clone();
            let is_connected = is_host_connected(&host);
            let entry = per_host
                .entry(host.clone())
                .or_insert_with(|| HostSnapshot {
                    host,
                    gpus: Vec::new(),
                    processes: Vec::new(),
                    is_connected,
                });
            entry.processes.push(row.clone());
        }

        // Ensure every known host tab contributes to the total count so
        // partial-coverage is computed across every node the operator
        // added, not just those with live GPUs.
        for host in &self.known_hosts {
            let is_connected = is_host_connected(host);
            per_host
                .entry(host.clone())
                .or_insert_with(|| HostSnapshot {
                    host: host.clone(),
                    gpus: Vec::new(),
                    processes: Vec::new(),
                    is_connected,
                });
        }

        let snapshots: Vec<HostSnapshot> = per_host.into_values().collect();
        let result = aggregate_users(&snapshots);

        self.users_aggregation_cache = UsersAggregationCache {
            data_version: Some(self.collector_data_version),
            result: Arc::new(result),
            order_key: None,
            visible_order: Arc::from(Vec::new()),
        };
        &self.users_aggregation_cache.result
    }

    /// Indices into [`Self::users_aggregation`]'s `users` in the order
    /// the Users table shows them (system accounts hidden when
    /// `filter_sys` is on, sorted by the active key).
    ///
    /// Memoised on `(collector_data_version, sort, filter_sys)`, so the
    /// renderer, the `Enter` drill-down and the CSV export share one
    /// order and a frame with no data or sort change does no work.
    pub fn users_visible_order(&mut self) -> &Arc<[usize]> {
        use crate::ui::aggregation::user::visible_user_order;

        let _ = self.users_aggregation();
        let key = (
            self.collector_data_version,
            self.users_tab_state.sort,
            self.users_tab_state.filter_sys,
        );
        if self.users_aggregation_cache.order_key != Some(key) {
            let order =
                visible_user_order(&self.users_aggregation_cache.result.users, key.1, key.2);
            self.users_aggregation_cache.visible_order = Arc::from(order);
            self.users_aggregation_cache.order_key = Some(key);
        }
        &self.users_aggregation_cache.visible_order
    }
}

impl SortCriteria {
    /// The device index GPU rows are ordered by within a host, parsed from
    /// `detail["index"]`. 0 when it is missing or not a number.
    pub fn gpu_index(g: &GpuInfo) -> u32 {
        g.detail
            .get("index")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0)
    }

    /// Compare two GPU rows. To sort a list use [`Self::sort_gpu_rows`],
    /// which parses each index once instead of on every comparison.
    pub fn sort_gpus(&self, a: &GpuInfo, b: &GpuInfo) -> Ordering {
        self.sort_gpus_keyed((a, Self::gpu_index(a)), (b, Self::gpu_index(b)))
    }

    /// Sort `rows`, which are positions in `gpus`, by this criterion.
    pub fn sort_gpu_rows(&self, gpus: &[GpuInfo], rows: &mut [usize]) {
        let mut keyed: Vec<(usize, u32)> = rows
            .iter()
            .map(|&row| (row, Self::gpu_index(&gpus[row])))
            .collect();
        keyed.sort_by(|&(a, a_index), &(b, b_index)| {
            self.sort_gpus_keyed((&gpus[a], a_index), (&gpus[b], b_index))
        });
        for (row, (sorted, _)) in rows.iter_mut().zip(keyed) {
            *row = sorted;
        }
    }

    /// [`Self::sort_gpus`] with [`Self::gpu_index`] of both rows supplied by
    /// the caller.
    pub fn sort_gpus_keyed(
        &self,
        (a, a_index): (&GpuInfo, u32),
        (b, b_index): (&GpuInfo, u32),
    ) -> Ordering {
        match self {
            SortCriteria::Default => {
                // Sort by hostname first, then by index (original behavior)
                a.hostname
                    .cmp(&b.hostname)
                    .then_with(|| a_index.cmp(&b_index))
            }
            SortCriteria::Utilization => {
                // Sort by utilization (descending), then by hostname and index
                compare_readings(b.utilization, a.utilization)
                    .then_with(|| a.hostname.cmp(&b.hostname))
                    .then_with(|| a_index.cmp(&b_index))
            }
            SortCriteria::GpuMemory => {
                // Sort by memory usage (descending), then by hostname and index
                b.used_memory
                    .cmp(&a.used_memory)
                    .then_with(|| a.hostname.cmp(&b.hostname))
                    .then_with(|| a_index.cmp(&b_index))
            }
            SortCriteria::Power => {
                // Sort by power consumption (descending), then by hostname and index
                compare_readings(b.power_consumption, a.power_consumption)
                    .then_with(|| a.hostname.cmp(&b.hostname))
                    .then_with(|| a_index.cmp(&b_index))
            }
            SortCriteria::Temperature => {
                // Sort by temperature (descending), then by hostname and index
                b.temperature
                    .cmp(&a.temperature)
                    .then_with(|| a.hostname.cmp(&b.hostname))
                    .then_with(|| a_index.cmp(&b_index))
            }
            _ => {
                // For process sorting criteria, fall back to default GPU sorting
                a.hostname
                    .cmp(&b.hostname)
                    .then_with(|| a_index.cmp(&b_index))
            }
        }
    }

    pub fn sort_processes(
        &self,
        a: &ProcessInfo,
        b: &ProcessInfo,
        direction: SortDirection,
    ) -> Ordering {
        let base_ordering = match self {
            SortCriteria::Pid => a.pid.cmp(&b.pid),
            SortCriteria::User => a.user.cmp(&b.user).then_with(|| a.pid.cmp(&b.pid)),
            SortCriteria::Priority => a.priority.cmp(&b.priority).then_with(|| a.pid.cmp(&b.pid)),
            SortCriteria::Nice => a
                .nice_value
                .cmp(&b.nice_value)
                .then_with(|| a.pid.cmp(&b.pid)),
            SortCriteria::VirtualMemory => a
                .memory_vms
                .cmp(&b.memory_vms)
                .then_with(|| a.pid.cmp(&b.pid)),
            SortCriteria::ResidentMemory => a
                .memory_rss
                .cmp(&b.memory_rss)
                .then_with(|| a.pid.cmp(&b.pid)),
            SortCriteria::State => a.state.cmp(&b.state).then_with(|| a.pid.cmp(&b.pid)),
            SortCriteria::CpuPercent => {
                compare_readings(a.cpu_percent, b.cpu_percent).then_with(|| a.pid.cmp(&b.pid))
            }
            SortCriteria::MemoryPercent => {
                compare_readings(a.memory_percent, b.memory_percent).then_with(|| a.pid.cmp(&b.pid))
            }
            SortCriteria::GpuPercent => compare_readings(a.gpu_utilization, b.gpu_utilization)
                .then_with(|| a.pid.cmp(&b.pid)),
            SortCriteria::GpuMemoryUsage => a
                .used_memory
                .cmp(&b.used_memory)
                .then_with(|| a.pid.cmp(&b.pid)),
            SortCriteria::CpuTime => a.cpu_time.cmp(&b.cpu_time).then_with(|| a.pid.cmp(&b.pid)),
            SortCriteria::Command => a.command.cmp(&b.command).then_with(|| a.pid.cmp(&b.pid)),
            // For GPU-related sorting or default, sort by PID
            _ => a.pid.cmp(&b.pid),
        };

        match direction {
            SortDirection::Ascending => base_ordering,
            SortDirection::Descending => base_ordering.reverse(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mark_failure_sanitizes_the_remote_message() {
        let mut cs = ConnectionStatus::new("u@h:22".to_string(), "ssh://u@h".to_string());
        cs.mark_failure("timeout: line one\nline\u{1b} two".into());
        assert_eq!(cs.last_error.as_deref(), Some("timeout: line one line two"));
        assert_eq!(cs.connection_state.as_deref(), Some("timeout"));
    }

    #[test]
    fn connection_status_tracks_ssh_chips() {
        // mark_failure with the SSH client's canonical error-label
        // prefixes should classify into the corresponding chip tag.
        let mut cs = ConnectionStatus::new("u@h:22".to_string(), "ssh://u@h".to_string());
        cs.mark_failure("auth-failed: SSH authentication failed".into());
        assert_eq!(cs.connection_state.as_deref(), Some("auth-failed"));
        cs.mark_failure("timeout: SSH connect timeout after 10s".into());
        assert_eq!(cs.connection_state.as_deref(), Some("timeout"));
        cs.mark_failure("host-key-rejected: host key not trusted".into());
        assert_eq!(cs.connection_state.as_deref(), Some("host-key-rejected"));
        cs.mark_failure("backing-off: next retry in 4s (3 consecutive failures)".into());
        assert_eq!(cs.connection_state.as_deref(), Some("backing-off"));
        cs.mark_failure("no-key: no usable SSH private key found".into());
        assert_eq!(cs.connection_state.as_deref(), Some("no-key"));
        cs.mark_failure("insecure-auth: token not sent over cleartext HTTP".into());
        assert_eq!(cs.connection_state.as_deref(), Some("insecure-auth"));
        cs.mark_failure("other: stuff".into());
        assert_eq!(cs.connection_state.as_deref(), Some("disconnected"));
        cs.mark_success();
        assert_eq!(cs.connection_state.as_deref(), Some("connected"));
    }

    #[test]
    fn test_is_local_mode() {
        // Test case 1: Local mode
        let mut state = AppState::new();
        state.is_local_mode = true;
        assert!(state.is_local_mode);

        // Test case 2: Remote mode
        state.is_local_mode = false;
        assert!(!state.is_local_mode);

        // Test case 3: Default is local mode
        let default_state = AppState::new();
        assert!(default_state.is_local_mode);
    }

    #[test]
    fn test_gpu_filter_default() {
        let state = AppState::new();
        // GPU filter should be disabled by default
        assert!(!state.gpu_filter_enabled);
    }

    #[test]
    fn test_filter_state_defaults() {
        let state = AppState::new();
        assert!(state.filter_query.is_none());
        assert_eq!(state.filter_input_mode, FilterInputMode::Idle);
        assert!(state.filter_buffer.is_empty());
        assert!(state.filter_recent.is_empty());
        assert!(state.filter_error.is_none());
        assert!(!state.alert_panel_open);
    }

    #[test]
    fn test_push_recent_filter_deduplicates_consecutive() {
        let mut state = AppState::new();
        state.push_recent_filter("temp>80".to_string());
        state.push_recent_filter("temp>80".to_string());
        assert_eq!(state.filter_recent.len(), 1);
    }

    #[test]
    fn test_push_recent_filter_caps_at_max() {
        let mut state = AppState::new();
        for i in 0..10 {
            state.push_recent_filter(format!("temp>{i}"));
        }
        assert_eq!(state.filter_recent.len(), FILTER_RECENT_MAX);
        // Newest first.
        assert_eq!(state.filter_recent[0], "temp>9");
    }

    #[test]
    fn test_push_alert_transition_caps_ring() {
        use crate::ui::alerts::{AlertLevel, AlertTransition, RuleKind};

        let mut state = AppState::new();
        for i in 0..60 {
            state.push_alert_transition(AlertTransition {
                timestamp: jiff::ZonedDateTime::now(),
                host: format!("h{i}"),
                gpu_index: Some(0),
                rule: RuleKind::Temperature,
                from: AlertLevel::Ok,
                to: AlertLevel::Warn,
                value: 85.0,
                threshold: 80.0,
                message: format!("msg{i}"),
                card_key: format!("GPU-{i}"),
            });
        }
        assert_eq!(state.alert_history.len(), ALERT_HISTORY_MAX);
        // Newest is in front.
        assert_eq!(state.alert_history[0].host, "h59");
    }

    #[test]
    fn test_gpu_filter_toggle() {
        let mut state = AppState::new();
        assert!(!state.gpu_filter_enabled);

        // Enable filter
        state.gpu_filter_enabled = true;
        assert!(state.gpu_filter_enabled);

        // Disable filter
        state.gpu_filter_enabled = false;
        assert!(!state.gpu_filter_enabled);
    }

    #[test]
    fn test_data_version_increment() {
        let mut state = AppState::new();
        let initial_version = state.data_version;

        state.mark_data_changed();
        assert_eq!(state.data_version, initial_version + 1);

        state.mark_data_changed();
        assert_eq!(state.data_version, initial_version + 2);
    }

    fn create_test_process(pid: u32, used_memory: u64) -> ProcessInfo {
        ProcessInfo {
            device_id: 0,
            device_uuid: "test-uuid".to_string(),
            pid,
            used_memory,
            process_name: format!("process_{pid}"),
            user: "testuser".to_string(),
            state: "S".to_string(),
            command: format!("/usr/bin/process_{pid}"),
            cpu_percent: 10.0,
            memory_percent: 5.0,
            gpu_utilization: 0.0,
            priority: 20,
            nice_value: 0,
            memory_vms: 1024 * 1024,
            memory_rss: 512 * 1024,
            cpu_time: 100,
            start_time: "00:00:00".to_string(),
            ppid: 1,
            threads: 1,
            uses_gpu: used_memory > 0,
        }
    }

    #[test]
    fn rows_without_a_reading_sort_last_when_descending() {
        for (criteria, set) in [
            (
                SortCriteria::CpuPercent,
                (|p, v| p.cpu_percent = v) as fn(&mut ProcessInfo, f64),
            ),
            (SortCriteria::MemoryPercent, |p, v| p.memory_percent = v),
            (SortCriteria::GpuPercent, |p, v| p.gpu_utilization = v),
        ] {
            let mut rows: Vec<ProcessInfo> = [f64::NAN, 5.0, f64::NAN, 90.0, 0.0]
                .into_iter()
                .zip(1..)
                .map(|(value, pid)| {
                    let mut row = create_test_process(pid, 0);
                    set(&mut row, value);
                    row
                })
                .collect();
            rows.sort_by(|a, b| criteria.sort_processes(a, b, SortDirection::Descending));
            let pids: Vec<u32> = rows.iter().map(|p| p.pid).collect();
            assert_eq!(pids, [4, 2, 5, 3, 1]);
        }
    }

    #[test]
    fn devices_without_a_reading_sort_last() {
        for (criteria, set) in [
            (
                SortCriteria::Utilization,
                (|g, v| g.utilization = v) as fn(&mut GpuInfo, f64),
            ),
            (SortCriteria::Power, |g, v| g.power_consumption = v),
        ] {
            let mut rows: Vec<GpuInfo> = [f64::NAN, -1.0, 90.0, 0.0]
                .into_iter()
                .zip(["nan", "absent", "busy", "idle"])
                .map(|(value, host)| {
                    let mut row = crate::view::render_snapshot::tests::test_gpu("u", "gpu", host);
                    set(&mut row, value);
                    row
                })
                .collect();
            rows.sort_by(|a, b| criteria.sort_gpus(a, b));
            let hosts: Vec<&str> = rows.iter().map(|g| g.hostname.as_str()).collect();
            assert_eq!(hosts, ["busy", "idle", "absent", "nan"]);
        }
    }

    #[test]
    fn test_sort_processes_by_pid_with_stability() {
        // Test that sorting is stable - equal primary keys should be sorted by PID
        let p1 = create_test_process(100, 1024);
        let p2 = create_test_process(200, 1024);
        let p3 = create_test_process(50, 1024);

        let criteria = SortCriteria::GpuMemoryUsage;

        // All have same GPU memory, so they should be sorted by PID as secondary key
        // In descending order, higher PID comes first (reversed from ascending)
        let ordering = criteria.sort_processes(&p1, &p2, SortDirection::Descending);
        assert_eq!(
            ordering,
            Ordering::Greater,
            "p1 (pid 100) should come after p2 (pid 200) in descending order"
        );

        // In ascending order, lower PID comes first
        let ordering = criteria.sort_processes(&p3, &p1, SortDirection::Ascending);
        assert_eq!(
            ordering,
            Ordering::Less,
            "p3 (pid 50) should come before p1 (pid 100) in ascending order"
        );
    }

    #[test]
    fn test_sort_processes_by_gpu_memory() {
        let p1 = create_test_process(100, 1024);
        let p2 = create_test_process(200, 2048);

        let criteria = SortCriteria::GpuMemoryUsage;

        // In descending order, higher memory should come first
        let ordering = criteria.sort_processes(&p1, &p2, SortDirection::Descending);
        assert_eq!(
            ordering,
            Ordering::Greater,
            "p1 (1024 MB) should come after p2 (2048 MB) in descending order"
        );

        // In ascending order, lower memory should come first
        let ordering = criteria.sort_processes(&p1, &p2, SortDirection::Ascending);
        assert_eq!(
            ordering,
            Ordering::Less,
            "p1 (1024 MB) should come before p2 (2048 MB) in ascending order"
        );
    }

    #[test]
    fn test_sort_processes_by_cpu_percent_with_stability() {
        let mut p1 = create_test_process(100, 0);
        let mut p2 = create_test_process(200, 0);
        let mut p3 = create_test_process(50, 0);

        p1.cpu_percent = 50.0;
        p2.cpu_percent = 50.0;
        p3.cpu_percent = 50.0;

        let criteria = SortCriteria::CpuPercent;

        // All have same CPU%, so they should be sorted by PID as secondary key
        // In ascending order, lower PID comes first
        let ordering = criteria.sort_processes(&p1, &p2, SortDirection::Ascending);
        assert_eq!(
            ordering,
            Ordering::Less,
            "p1 (pid 100) should come before p2 (pid 200) when CPU% is equal (ascending)"
        );

        // In descending order, higher PID comes first (reversed)
        let ordering = criteria.sort_processes(&p3, &p1, SortDirection::Descending);
        assert_eq!(
            ordering,
            Ordering::Greater,
            "p3 (pid 50) should come after p1 (pid 100) in descending order"
        );
    }

    #[test]
    fn test_sort_processes_multiple_criteria() {
        let mut p1 = create_test_process(100, 1024);
        let mut p2 = create_test_process(200, 2048);
        let mut p3 = create_test_process(50, 1024);

        p1.memory_percent = 10.0;
        p2.memory_percent = 20.0;
        p3.memory_percent = 10.0;

        // Test MemoryPercent criteria
        let criteria = SortCriteria::MemoryPercent;
        let ordering = criteria.sort_processes(&p1, &p2, SortDirection::Descending);
        assert_eq!(
            ordering,
            Ordering::Greater,
            "p1 (10%) should come after p2 (20%) in descending order"
        );

        // p1 and p3 have same memory%, should be sorted by PID
        // In descending order, the order is reversed: lower PID (p3=50) > higher PID (p1=100)
        // So p1 (100) compared to p3 (50): base ordering = Less (100 > 50 in PID cmp)
        // After reverse for descending: Greater
        // Wait, let me think again:
        // base_ordering: a.pid.cmp(&b.pid) where a=p1(100), b=p3(50) -> 100.cmp(&50) = Greater
        // After reverse for descending: Less
        let ordering = criteria.sort_processes(&p1, &p3, SortDirection::Descending);
        assert_eq!(
            ordering,
            Ordering::Less,
            "p1 (pid 100) should come before p3 (pid 50) in descending sort (reversed from ascending)"
        );

        // In ascending order, lower PID comes first
        let ordering = criteria.sort_processes(&p1, &p3, SortDirection::Ascending);
        assert_eq!(
            ordering,
            Ordering::Greater,
            "p1 (pid 100) should come after p3 (pid 50) in ascending order"
        );
    }

    // ------------------------------------------------------------------
    // ReplayState::cycle_speed — speed ladder and NaN guard
    // ------------------------------------------------------------------

    fn make_replay_state(speed: f32) -> ReplayState {
        ReplayState {
            paused: false,
            speed,
            current_seq: 0,
            total_frames: 0,
            elapsed: std::time::Duration::ZERO,
            at_eof: false,
            replay_loop: false,
            pending_seek: None,
            pending_step: None,
            timecode_input_mode: false,
            timecode_buffer: String::new(),
            timecode_error: None,
        }
    }

    /// `cycle_speed(true)` must advance through the ladder, wrapping at
    /// the top.
    #[test]
    fn cycle_speed_up_advances_ladder() {
        let mut rs = make_replay_state(1.0);
        rs.cycle_speed(true);
        assert_eq!(rs.speed, 2.0, "1.0x → 2.0x");
        rs.cycle_speed(true);
        assert_eq!(rs.speed, 4.0, "2.0x → 4.0x");
        rs.cycle_speed(true);
        assert_eq!(rs.speed, 8.0, "4.0x → 8.0x");
        // Already at the top; should stay clamped.
        rs.cycle_speed(true);
        assert_eq!(rs.speed, 8.0, "8.0x is the ceiling");
    }

    /// `cycle_speed(false)` must retreat through the ladder.
    #[test]
    fn cycle_speed_down_retreats_ladder() {
        let mut rs = make_replay_state(1.0);
        rs.cycle_speed(false);
        assert_eq!(rs.speed, 0.5, "1.0x → 0.5x");
        rs.cycle_speed(false);
        assert_eq!(rs.speed, 0.25, "0.5x → 0.25x");
        // Already at the floor; should stay clamped.
        rs.cycle_speed(false);
        assert_eq!(rs.speed, 0.25, "0.25x is the floor");
    }

    /// A NaN starting speed must not panic. `cycle_speed` selects the
    /// nearest ladder rung (NaN comparisons all fail so the fallback is
    /// index 0 = 0.25x) and then steps from there.  The resulting speed
    /// is always a finite ladder value.
    #[test]
    fn cycle_speed_nan_input_does_not_panic() {
        let mut rs = make_replay_state(f32::NAN);
        // Must not panic.
        rs.cycle_speed(true);
        assert!(
            rs.speed.is_finite(),
            "speed must be finite after cycling from NaN"
        );
        // Should be on the ladder.
        assert!(
            ReplayState::SPEED_LADDER.contains(&rs.speed),
            "speed must be a ladder value after cycling from NaN, got {}",
            rs.speed
        );
    }

    /// Sorting with indices parsed once gives the order of the comparison that
    /// parses them itself, for every criterion (issue #577).
    #[test]
    fn keyed_gpu_sort_matches_the_unkeyed_one() {
        use crate::view::render_snapshot::tests::test_gpu;
        let gpus: Vec<GpuInfo> = (0..60_u32)
            .map(|i| {
                let mut gpu = test_gpu(&format!("GPU-{i}"), "H100", &format!("node-{}", i % 3));
                gpu.utilization = f64::from(i * 7 % 4);
                gpu.used_memory = u64::from(i * 5 % 3);
                gpu.power_consumption = f64::from(i * 11 % 5);
                gpu.temperature = i * 13 % 4;
                // Two-digit indices, where text and numbers sort differently,
                // and rows without a usable one.
                match i % 10 {
                    0 => {}
                    1 => drop(gpu.detail.insert("index".into(), "n/a".into())),
                    _ => drop(gpu.detail.insert("index".into(), (i * 17 % 60).to_string())),
                }
                gpu
            })
            .collect();
        for criteria in [
            SortCriteria::Pid,
            SortCriteria::User,
            SortCriteria::Priority,
            SortCriteria::Nice,
            SortCriteria::VirtualMemory,
            SortCriteria::ResidentMemory,
            SortCriteria::State,
            SortCriteria::CpuPercent,
            SortCriteria::MemoryPercent,
            SortCriteria::GpuPercent,
            SortCriteria::GpuMemoryUsage,
            SortCriteria::CpuTime,
            SortCriteria::Command,
            SortCriteria::Default,
            SortCriteria::Utilization,
            SortCriteria::GpuMemory,
            SortCriteria::Power,
            SortCriteria::Temperature,
        ] {
            for a in &gpus {
                for b in &gpus {
                    let keyed = criteria.sort_gpus_keyed(
                        (a, SortCriteria::gpu_index(a)),
                        (b, SortCriteria::gpu_index(b)),
                    );
                    assert_eq!(keyed, criteria.sort_gpus(a, b), "{criteria:?}");
                }
            }
            // Every other row, to cover a list limited to one host.
            let mut expected: Vec<usize> = (0..gpus.len()).step_by(2).collect();
            let mut rows = expected.clone();
            expected.sort_by(|&a, &b| criteria.sort_gpus(&gpus[a], &gpus[b]));
            criteria.sort_gpu_rows(&gpus, &mut rows);
            assert_eq!(rows, expected, "{criteria:?}");
        }

        // The default order, stated independently of the comparison.
        let mut rows: Vec<usize> = (0..gpus.len()).collect();
        SortCriteria::Default.sort_gpu_rows(&gpus, &mut rows);
        let mut expected: Vec<usize> = (0..gpus.len()).collect();
        expected.sort_by_key(|&i| {
            let index = gpus[i].detail.get("index").map(|s| s.parse::<u32>());
            let index = index.and_then(Result::ok).unwrap_or(0);
            (gpus[i].hostname.clone(), index)
        });
        assert_eq!(rows, expected);
    }
}
