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

//! Renderer for the cluster-wide Users tab (issue #189).
//!
//! The renderer is deliberately pure: it consumes borrowed slices of
//! [`UserAggregate`] plus a few small view-state fields and writes into
//! a [`std::io::Write`] target.  No terminal-size probes happen here —
//! the caller passes the resolved width / available rows.

use std::io::Write;

use crossterm::{
    queue,
    style::{Color, Print},
};

use crate::app_state::UsersTabState;
use crate::network::metrics_parser::ParsedProcessRow;
use crate::ui::aggregation::user::{
    UNATTRIBUTED_DISPLAY, UNATTRIBUTED_USER, UserAggregate, UserAggregationResult, UserSortKey,
    format_longest,
};
use crate::ui::renderers::utils::truncate_str;
use crate::ui::text::{fit_to_width, pad_to_width, print_colored_text, truncate_to_width};
use crate::ui::totals::saturating_sum;

/// Column widths for the top-level Users table.  The rightmost
/// `COMMAND` column takes whatever space is left; these widths are the
/// fixed part.
const COL_USER: usize = 22;
const COL_NODES: usize = 6;
const COL_GPUS: usize = 6;
const COL_PROCS: usize = 6;
const COL_VRAM: usize = 10;
const COL_POWER: usize = 10;
const COL_LONGEST: usize = 16;
const COMMAND_MIN: usize = 12;

/// Layout constants for drill-down rows.
const DRILL_HOST: usize = 18;
const DRILL_GPUS: usize = 16;
const DRILL_VRAM: usize = 10;
const DRILL_POWER: usize = 10;
const DRILL_PIDS: usize = 6;

/// Result of [`render_users_tab`].
///
/// `visible_rows` is the number of rows the frame drew. The event handler
/// reads its bounds from `AppState::users_aggregation()` directly, so only
/// the tests read it here.
pub struct UsersRenderResult {
    #[cfg(test)]
    pub visible_rows: usize,
}

/// Render the top-level Users table (or the drill-down view when the
/// operator has hit `Enter`).  Returns the number of rows currently
/// visible so callers can bound keyboard navigation.
///
/// `visible_order` holds indices into `aggregation.users` in display
/// order (filter and sort already applied, see
/// `AppState::users_visible_order`), so no row is cloned or re-sorted
/// per frame.
///
/// `remote_process_info` is only consulted when the operator has
/// drilled past the per-host table into the per-process view
/// (second `Enter` → `drill_user.is_some()` *and* `drill_host.is_some()`).
/// Filtering happens here, in the renderer, because it is cheap for a
/// single-user-single-host subset and keeps the aggregation side
/// unaware of the UI drill-down state.
pub fn render_users_tab<W: Write>(
    stdout: &mut W,
    aggregation: &UserAggregationResult,
    visible_order: &[usize],
    tab_state: &UsersTabState,
    remote_process_info: &[ParsedProcessRow],
    cols: u16,
    rows_available: u16,
) -> UsersRenderResult {
    // Drill-down takes precedence when a user is selected. Two levels:
    //   1. `drill_user = Some`, `drill_host = None` → per-host table
    //   2. `drill_user = Some`, `drill_host = Some` → per-process list
    //      on `(drill_user, drill_host)` — the second-level view
    //      required by the issue #189 spec ("Enter again drills to the
    //      full process list for that user on the selected node").
    if let Some(user_name) = &tab_state.drill_user
        && let Some(user) = aggregation.users.iter().find(|u| u.user == *user_name)
    {
        if let Some(host) = &tab_state.drill_host {
            return render_drill_processes(
                stdout,
                user_name,
                host,
                user,
                remote_process_info,
                tab_state,
                cols,
                rows_available,
            );
        }
        return render_drill_down(stdout, user, tab_state, cols, rows_available);
    }

    // ------------------------------------------------------------------
    // Rows in display order, borrowed from the memoised aggregation.
    // ------------------------------------------------------------------
    let rows: Vec<&UserAggregate> = visible_order
        .iter()
        .filter_map(|&i| aggregation.users.get(i))
        .collect();

    // ------------------------------------------------------------------
    // Banners
    // ------------------------------------------------------------------
    render_banner(stdout, aggregation, tab_state, rows.len(), cols as usize);

    // ------------------------------------------------------------------
    // Header
    // ------------------------------------------------------------------
    render_table_header(stdout, tab_state.sort, cols as usize);

    // ------------------------------------------------------------------
    // Body
    // ------------------------------------------------------------------
    // Summary line (1) + optional partial chip (0/1) + optional export
    // toast (0/1) + header row (1) = between 2 and 4 rows above the
    // body. Compute dynamically so the body never eats into the
    // footer when every optional chip is hidden.
    let footer_rows: u16 = 2; // "Showing..." + in-tab hints
    let banner_rows = compute_banner_rows(aggregation, tab_state);
    let body_budget = rows_available
        .saturating_sub(footer_rows)
        .saturating_sub(banner_rows) as usize;
    let body_budget = body_budget.max(1);

    if rows.is_empty() {
        render_empty_message(stdout, aggregation, cols as usize);
        // Even in the empty-state case, footer is still useful.
        render_footer(stdout, 0, 0, tab_state, cols as usize);
        return UsersRenderResult {
            #[cfg(test)]
            visible_rows: 0,
        };
    }

    let visible_rows = rows.len().min(body_budget);
    let selected = tab_state.selected_row.min(visible_rows.saturating_sub(1));

    for (i, user) in rows.iter().take(visible_rows).enumerate() {
        render_user_row(stdout, user, i == selected, cols as usize);
    }

    render_footer(stdout, rows.len(), visible_rows, tab_state, cols as usize);

    UsersRenderResult {
        #[cfg(test)]
        visible_rows,
    }
}

/// Compute the exact height of the header area above the body so the
/// body budget matches what `render_banner` will actually print.
///
/// Always includes:
/// - 1 row for the summary line (`Users: N | Reporting nodes: …`).
/// - 1 row for the column header (`USER  NODES  GPUs …`).
///
/// Conditionally includes:
/// - 1 row for the partial-coverage chip (when `aggregation.is_partial()`).
/// - 1 row for the export-toast line (when either
///   `last_export_path` or `last_export_error` is populated).
///
/// Returns 2 when no optional chips are shown, 4 when both are shown.
fn compute_banner_rows(aggregation: &UserAggregationResult, tab_state: &UsersTabState) -> u16 {
    let mut rows = 2u16; // summary + column header
    if aggregation.is_partial() {
        rows += 1;
    }
    if tab_state.last_export_path.is_some() || tab_state.last_export_error.is_some() {
        rows += 1;
    }
    rows
}

// ---------------------------------------------------------------------
// Banners
// ---------------------------------------------------------------------

fn render_banner<W: Write>(
    stdout: &mut W,
    aggregation: &UserAggregationResult,
    tab_state: &UsersTabState,
    total_users: usize,
    cols: usize,
) {
    // Summary line: totals.
    let total_vram = saturating_sum(aggregation.users.iter().map(|u| u.vram_bytes));
    let total_nodes = aggregation.total_hosts;
    let mut summary = format!(
        " Users: {total_users}  |  Reporting nodes: {}/{total_nodes}  |  Total VRAM: {}",
        aggregation.reporting_hosts,
        format_bytes(total_vram),
    );
    if tab_state.filter_sys {
        summary.push_str("  |  sys-hidden");
    }
    print_colored_text(
        stdout,
        &fit_to_width(&summary, cols),
        Color::White,
        Some(Color::Blue),
        None,
    );
    queue!(stdout, Print("\r\n")).unwrap();

    // Partial-coverage chip.
    if aggregation.is_partial() {
        let chip = format!(
            " ⚠ partial coverage: {} of {} nodes reporting process data",
            aggregation.reporting_hosts, aggregation.total_hosts
        );
        print_colored_text(
            stdout,
            &fit_to_width(&chip, cols),
            Color::Black,
            Some(Color::Yellow),
            None,
        );
        queue!(stdout, Print("\r\n")).unwrap();
    }

    // Export toast (remembered across frames until the next export).
    if let Some(path) = &tab_state.last_export_path {
        let toast = format!(" ✓ Exported to {path}");
        print_colored_text(
            stdout,
            &fit_to_width(&toast, cols),
            Color::Green,
            None,
            None,
        );
        queue!(stdout, Print("\r\n")).unwrap();
    } else if let Some(err) = &tab_state.last_export_error {
        let toast = format!(" ✗ Export failed: {err}");
        print_colored_text(stdout, &fit_to_width(&toast, cols), Color::Red, None, None);
        queue!(stdout, Print("\r\n")).unwrap();
    }
}

// ---------------------------------------------------------------------
// Empty-state message
// ---------------------------------------------------------------------

fn render_empty_message<W: Write>(
    stdout: &mut W,
    aggregation: &UserAggregationResult,
    cols: usize,
) {
    let msg = if aggregation.reporting_hosts == 0 {
        "  No process data is available on any host.  Start the API server with \
         `all-smi api --processes` to populate this tab."
    } else if aggregation.users.is_empty() {
        "  No processes are reported.  Either none is using an accelerator, or \
         the API servers run without `--processes`."
    } else {
        "  No user matches the current filter.  Press `f` to show system \
         accounts."
    };
    let _ = cols; // explicit: we pad in print_colored_text via truncate below
    print_colored_text(stdout, msg, Color::DarkGrey, None, None);
    queue!(stdout, Print("\r\n")).unwrap();
}

// ---------------------------------------------------------------------
// Header
// ---------------------------------------------------------------------

fn render_table_header<W: Write>(stdout: &mut W, sort: UserSortKey, cols: usize) {
    let header = format_user_header(sort, cols);
    print_colored_text(stdout, &header, Color::Black, Some(Color::White), None);
    queue!(stdout, Print("\r\n")).unwrap();
}

fn format_user_header(sort: UserSortKey, cols: usize) -> String {
    let command_width = command_column_width(cols);
    let mk = |label: &str, key: UserSortKey| {
        if key == sort {
            format!("▼{label}")
        } else {
            format!(" {label}")
        }
    };
    let user = mk("USER", UserSortKey::User);
    let nodes = mk("NODES", UserSortKey::Nodes);
    let gpus = " GPUs";
    let procs = " PROCS";
    let vram = mk("VRAM", UserSortKey::Memory);
    let power = mk("POWER*", UserSortKey::Power);
    let longest = mk("LONGEST", UserSortKey::Longest);
    let cmd = "CMD (top-1 by GPU mem)";
    let user_w = COL_USER;
    let nodes_w = COL_NODES + 1; // extra space for the sort marker
    let gpus_w = COL_GPUS;
    let procs_w = COL_PROCS;
    let vram_w = COL_VRAM + 1;
    let power_w = COL_POWER + 1;
    let longest_w = COL_LONGEST + 1;
    let cmd_w = command_width;
    format!(
        "{user:<user_w$}{nodes:>nodes_w$}{gpus:>gpus_w$}{procs:>procs_w$}{vram:>vram_w$}{power:>power_w$}{longest:>longest_w$} {cmd:<cmd_w$}",
    )
    .chars()
    .take(cols)
    .collect()
}

fn command_column_width(cols: usize) -> usize {
    // Fixed columns + spaces between.  See render_user_row for the
    // exact layout; we mirror the widths here.
    let fixed = COL_USER + COL_NODES + COL_GPUS + COL_PROCS + COL_VRAM + COL_POWER + COL_LONGEST;
    cols.saturating_sub(fixed + 1).max(COMMAND_MIN)
}

// ---------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------

fn render_user_row<W: Write>(stdout: &mut W, user: &UserAggregate, selected: bool, cols: usize) {
    let display_user = if user.user == UNATTRIBUTED_USER {
        UNATTRIBUTED_DISPLAY.to_string()
    } else {
        truncate_str(&user.user, COL_USER)
    };
    let command_width = command_column_width(cols);
    let nodes = user.node_count;
    let gpus = user.gpu_count;
    let procs = user.process_count;
    let vram = format_bytes(user.vram_bytes);
    let power = format_power(user.power_watts);
    let longest = format_longest(user.longest_seconds);
    // Padded here rather than in the format string, which counts characters.
    let display_user = pad_to_width(&display_user, COL_USER);
    let cmd = truncate_str(&user.top_command, command_width);
    let cmd = pad_to_width(&cmd, command_width);
    let nodes_w = COL_NODES;
    let gpus_w = COL_GPUS;
    let procs_w = COL_PROCS;
    let vram_w = COL_VRAM;
    let power_w = COL_POWER;
    let longest_w = COL_LONGEST;
    let row = format!(
        "{display_user}{nodes:>nodes_w$}{gpus:>gpus_w$}{procs:>procs_w$}{vram:>vram_w$}{power:>power_w$}{longest:>longest_w$} {cmd}",
    );
    let row_trunc = truncate_to_width(&row, cols);
    let fg = if user.is_system {
        Color::DarkGrey
    } else {
        Color::White
    };
    if selected {
        print_colored_text(stdout, &row_trunc, Color::Black, Some(Color::Cyan), None);
    } else {
        print_colored_text(stdout, &row_trunc, fg, None, None);
    }
    queue!(stdout, Print("\r\n")).unwrap();
}

// ---------------------------------------------------------------------
// Footer
// ---------------------------------------------------------------------

fn render_footer<W: Write>(
    stdout: &mut W,
    total: usize,
    visible: usize,
    tab_state: &UsersTabState,
    cols: usize,
) {
    let showing = format!(
        "  Showing {visible}/{total} users  |  sort: {}  |  sys: {}",
        describe_sort(tab_state.sort),
        if tab_state.filter_sys {
            "hidden"
        } else {
            "shown"
        },
    );
    print_colored_text(
        stdout,
        &fit_to_width(&showing, cols),
        Color::DarkGrey,
        None,
        None,
    );
    queue!(stdout, Print("\r\n")).unwrap();

    let hints = "  Keys: u user  m memory  p power  n nodes  t longest | \
                 Enter drill  ESC back  f filter-sys  e export CSV";
    print_colored_text(stdout, &fit_to_width(hints, cols), Color::Green, None, None);
    queue!(stdout, Print("\r\n")).unwrap();
}

fn describe_sort(key: UserSortKey) -> &'static str {
    match key {
        UserSortKey::User => "user",
        UserSortKey::Memory => "memory",
        UserSortKey::Power => "power*",
        UserSortKey::Nodes => "nodes",
        UserSortKey::Longest => "longest",
    }
}

// ---------------------------------------------------------------------
// Drill-down
// ---------------------------------------------------------------------

fn render_drill_down<W: Write>(
    stdout: &mut W,
    user: &UserAggregate,
    tab_state: &UsersTabState,
    cols: u16,
    rows_available: u16,
) -> UsersRenderResult {
    let cols = cols as usize;
    let banner = format!(
        " User: {user}  |  {nodes} nodes  |  {gpus} GPUs  |  VRAM {vram}  |  POWER* {power}",
        user = if user.user == UNATTRIBUTED_USER {
            UNATTRIBUTED_DISPLAY.to_string()
        } else {
            user.user.clone()
        },
        nodes = user.node_count,
        gpus = user.gpu_count,
        vram = format_bytes(user.vram_bytes),
        power = format_power(user.power_watts),
    );
    print_colored_text(
        stdout,
        &fit_to_width(&banner, cols),
        Color::Black,
        Some(Color::Cyan),
        None,
    );
    queue!(stdout, Print("\r\n")).unwrap();

    let sub = format!(
        "  ESC to exit drill-down  |  {procs} processes running",
        procs = user.process_count
    );
    print_colored_text(
        stdout,
        &fit_to_width(&sub, cols),
        Color::DarkGrey,
        None,
        None,
    );
    queue!(stdout, Print("\r\n")).unwrap();

    let host = "HOST";
    let gpus_hdr = "GPUs";
    let vram_hdr = "VRAM";
    let power_hdr = "POWER*";
    let pids_hdr = "PIDS";
    let host_w = DRILL_HOST;
    let gpus_w = DRILL_GPUS;
    let vram_w = DRILL_VRAM;
    let power_w = DRILL_POWER;
    let pids_w = DRILL_PIDS;
    let header = format!(
        "{host:<host_w$}{gpus_hdr:<gpus_w$}{vram_hdr:>vram_w$}{power_hdr:>power_w$}{pids_hdr:>pids_w$} COMMAND",
    );
    print_colored_text(
        stdout,
        &fit_to_width(&header, cols),
        Color::Black,
        Some(Color::White),
        None,
    );
    queue!(stdout, Print("\r\n")).unwrap();

    let fixed = DRILL_HOST + DRILL_GPUS + DRILL_VRAM + DRILL_POWER + DRILL_PIDS;
    let command_width = cols.saturating_sub(fixed + 1).max(COMMAND_MIN);

    let budget = rows_available.saturating_sub(4) as usize;
    let body_budget = budget.max(1);
    let visible_rows = user.per_host.len().min(body_budget);
    let selected_host = tab_state.drill_host.as_deref();

    for (i, per_host) in user.per_host.iter().take(visible_rows).enumerate() {
        let gpu_range = format_gpu_range(&per_host.gpu_indices);
        let host = truncate_str(&per_host.host, DRILL_HOST - 1);
        let gpus = truncate_str(&gpu_range, DRILL_GPUS - 1);
        let vram = format_bytes(per_host.vram_bytes);
        let power = format_power(per_host.power_watts);
        let pids = per_host.pid_count;
        let cmd = truncate_str(&per_host.top_command, command_width);
        let host = pad_to_width(&host, DRILL_HOST);
        let gpus = pad_to_width(&gpus, DRILL_GPUS);
        let cmd = pad_to_width(&cmd, command_width);
        let vram_w = DRILL_VRAM;
        let power_w = DRILL_POWER;
        let pids_w = DRILL_PIDS;
        let row = format!("{host}{gpus}{vram:>vram_w$}{power:>power_w$}{pids:>pids_w$} {cmd}",);
        let row_trunc = truncate_to_width(&row, cols);

        let is_selected_host = selected_host == Some(per_host.host.as_str())
            || (selected_host.is_none() && i == tab_state.selected_row.min(visible_rows - 1));
        if is_selected_host {
            print_colored_text(stdout, &row_trunc, Color::Black, Some(Color::Cyan), None);
        } else {
            print_colored_text(stdout, &row_trunc, Color::White, None, None);
        }
        queue!(stdout, Print("\r\n")).unwrap();
    }

    UsersRenderResult {
        #[cfg(test)]
        visible_rows,
    }
}

// ---------------------------------------------------------------------
// Second-level drill-down: full process list on (user, host)
// ---------------------------------------------------------------------

/// Fixed column widths for the per-process list that the second `Enter`
/// opens on the Users tab.  We roll our own layout here because the
/// in-tab hotkeys (`u`/`m`/`p`/…) collide with the process renderer's
/// global sort bindings and because our row source is
/// [`ParsedProcessRow`] (remote wire format), not [`crate::device::ProcessInfo`].
const PROC_PID: usize = 7;
const PROC_GPU: usize = 5;
const PROC_VRAM: usize = 10;
const PROC_CPU: usize = 6;
const PROC_START: usize = 11;

/// Render the full list of processes the given `user` owns on the
/// given `host`.  Reached by pressing `Enter` a second time on the
/// Users tab (first Enter drills a user → per-host, second Enter
/// drills a host → per-process).  ESC in the event handler clears
/// `drill_host` first, returning to the per-host view rendered by
/// [`render_drill_down`]; a second ESC clears `drill_user`.
///
/// The row source is the raw `remote_process_info` slice rather than
/// anything derived — the aggregation is already collapsed per-user,
/// so the per-row PID / command / start-time / VRAM data is only
/// available on the wire rows.  We filter by `(host, user)` inline
/// because the set is small (one user on one host) and repeating the
/// filter on every frame is measurably cheaper than materialising an
/// index during aggregation.
#[allow(clippy::too_many_arguments)]
fn render_drill_processes<W: Write>(
    stdout: &mut W,
    user_name: &str,
    host: &str,
    user: &UserAggregate,
    remote_process_info: &[ParsedProcessRow],
    tab_state: &UsersTabState,
    cols: u16,
    rows_available: u16,
) -> UsersRenderResult {
    let cols_usize = cols as usize;

    // Banner #1 — user/host identity line so the operator knows where
    // they landed.  Mirrors the colour scheme of the per-host banner.
    let display_user = if user_name == UNATTRIBUTED_USER {
        UNATTRIBUTED_DISPLAY.to_string()
    } else {
        user_name.to_string()
    };
    let banner = format!(" User: {display_user}  |  Host: {host}  |  per-process view");
    print_colored_text(
        stdout,
        &fit_to_width(&banner, cols_usize),
        Color::Black,
        Some(Color::Cyan),
        None,
    );
    queue!(stdout, Print("\r\n")).unwrap();

    // Pull the per-host breakdown for this host so the subheader can
    // show totals without re-filtering the raw rows.
    let per_host = user.per_host.iter().find(|p| p.host == host);
    let sub = match per_host {
        Some(ph) => format!(
            "  ESC returns to per-host view  |  {pids} PIDs  |  VRAM {vram}  |  POWER* {power}",
            pids = ph.pid_count,
            vram = format_bytes(ph.vram_bytes),
            power = format_power(ph.power_watts),
        ),
        None => "  ESC returns to per-host view  |  (no rows for this host)".to_string(),
    };
    print_colored_text(
        stdout,
        &fit_to_width(&sub, cols_usize),
        Color::DarkGrey,
        None,
        None,
    );
    queue!(stdout, Print("\r\n")).unwrap();

    // Column header.
    let fixed = PROC_PID + PROC_GPU + PROC_VRAM + PROC_CPU + PROC_START;
    let command_w = cols_usize.saturating_sub(fixed + 5).max(COMMAND_MIN);
    let pid_w = PROC_PID;
    let gpu_w = PROC_GPU;
    let vram_w = PROC_VRAM;
    let cpu_w = PROC_CPU;
    let start_w = PROC_START;
    let cmd_w = command_w;
    let header = format!(
        "{pid:>pid_w$} {gpu:>gpu_w$} {vram:>vram_w$} {cpu:>cpu_w$} {start:>start_w$} {cmd:<cmd_w$}",
        pid = "PID",
        gpu = "GPU",
        vram = "VRAM",
        cpu = "CPU%",
        start = "START(s)",
        cmd = "COMMAND",
    );
    print_colored_text(
        stdout,
        &fit_to_width(&header, cols_usize),
        Color::Black,
        Some(Color::White),
        None,
    );
    queue!(stdout, Print("\r\n")).unwrap();

    // Filter the wire rows down to this (host, user) pair. Matching
    // the `UNATTRIBUTED_USER` sentinel goes through an explicit
    // branch because the wire rows carry the empty string for
    // missing users, not the display sentinel.
    let mut rows: Vec<&ParsedProcessRow> = remote_process_info
        .iter()
        .filter(|row| {
            if row.host != host {
                return false;
            }
            if user_name == UNATTRIBUTED_USER {
                row.user.is_empty()
            } else {
                row.user == user_name
            }
        })
        .collect();
    // Stable ordering: descending VRAM (biggest hog first), tie-break
    // on PID so successive renders don't flip rows.
    rows.sort_by(|a, b| {
        b.gpu_memory_bytes
            .cmp(&a.gpu_memory_bytes)
            .then_with(|| a.pid.cmp(&b.pid))
    });

    // Body budget: subtract the 3 rows we already printed (banner,
    // sub, header).  Keep at least one row even on very short
    // terminals so the operator sees something.
    let budget = rows_available.saturating_sub(3) as usize;
    let body_budget = budget.max(1);
    let visible_rows = rows.len().min(body_budget);

    if rows.is_empty() {
        let msg = "  (no process rows for this user on this host)";
        print_colored_text(stdout, msg, Color::DarkGrey, None, None);
        queue!(stdout, Print("\r\n")).unwrap();
        return UsersRenderResult {
            #[cfg(test)]
            visible_rows: 0,
        };
    }

    for row in rows.iter().take(visible_rows) {
        let pid = row.pid;
        let gpu = row.gpu_index;
        let vram = format_bytes(row.gpu_memory_bytes);
        // `cpu_pct_tenths` = 125 means 12.5 %.
        let cpu = format!("{:.1}", (row.cpu_pct_tenths as f64) / 10.0);
        let start = if row.start_time_seconds == 0 {
            "—".to_string()
        } else {
            format_longest(row.start_time_seconds)
        };
        // Prefer full command line, fall back to short name; keeps the
        // column non-empty for kernel threads that only expose `name`.
        let cmd_src = if !row.command.is_empty() {
            row.command.as_str()
        } else {
            row.name.as_str()
        };
        let cmd = truncate_str(cmd_src, command_w);
        let cmd = pad_to_width(&cmd, command_w);

        let line = format!(
            "{pid:>pid_w$} {gpu:>gpu_w$} {vram:>vram_w$} {cpu:>cpu_w$} {start:>start_w$} {cmd}",
        );
        let line_trunc = truncate_to_width(&line, cols_usize);
        print_colored_text(stdout, &line_trunc, Color::White, None, None);
        queue!(stdout, Print("\r\n")).unwrap();
    }

    let _ = tab_state; // reserved for future per-row selection

    UsersRenderResult {
        #[cfg(test)]
        visible_rows,
    }
}

/// Collapse an ordered set of GPU indices into a run-length string
/// (`0-3, 5, 8-9`).  Makes the drill-down `GPUs` column readable.
fn format_gpu_range(indices: &std::collections::BTreeSet<u32>) -> String {
    if indices.is_empty() {
        return String::new();
    }
    let mut parts: Vec<String> = Vec::new();
    let mut iter = indices.iter().copied();
    let Some(mut start) = iter.next() else {
        return String::new();
    };
    let mut end = start;
    for i in iter {
        if i == end + 1 {
            end = i;
        } else {
            parts.push(fmt_range(start, end));
            start = i;
            end = i;
        }
    }
    parts.push(fmt_range(start, end));
    parts.join(",")
}

fn fmt_range(start: u32, end: u32) -> String {
    if start == end {
        start.to_string()
    } else {
        format!("{start}-{end}")
    }
}

// ---------------------------------------------------------------------
// Formatting helpers
// ---------------------------------------------------------------------

/// Format bytes as a human-readable string with 2-digit resolution.
/// Always emits an ASCII unit suffix so column widths stay predictable.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    if bytes == 0 {
        return "0 B".to_string();
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if value >= 100.0 || unit == 0 {
        format!("{value:.0} {}", UNITS[unit])
    } else if value >= 10.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

/// Format watts as kW when >= 1 000 W, otherwise as W.  `—` for zero.
pub fn format_power(watts: f64) -> String {
    if watts <= 0.0 {
        return "—".to_string();
    }
    if watts >= 1_000.0 {
        format!("{:.2} kW", watts / 1_000.0)
    } else if watts >= 100.0 {
        format!("{watts:.0} W")
    } else {
        format!("{watts:.1} W")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn aggregate(user: &str, vram_bytes: u64) -> UserAggregate {
        let per_host = crate::ui::aggregation::user::UserPerHost {
            host: "서울-서버-노드-이름이-길다".to_string(),
            gpu_indices: [0, 1].into(),
            vram_bytes,
            power_watts: 1.0,
            pid_count: 1,
            top_command: "/opt/모델/実行 --학습🚀 ".repeat(8),
        };
        UserAggregate {
            user: user.to_string(),
            is_system: false,
            node_count: 1,
            gpu_count: 2,
            process_count: 1,
            vram_bytes,
            power_watts: 1.0,
            longest_seconds: 60,
            top_command: per_host.top_command.clone(),
            per_host: vec![per_host],
        }
    }

    #[test]
    fn rows_with_wide_characters_fill_the_terminal_width() {
        use crate::ui::text::ansi_display_width;

        for user in ["alice", "한국어사용자이름이아주길다", "한국어"] {
            let user = aggregate(user, 1024);
            for cols in [100usize, 101, 160] {
                let mut out = Vec::new();
                render_user_row(&mut out, &user, false, cols);
                render_user_row(&mut out, &user, true, cols);
                let tab_state = UsersTabState::default();
                render_drill_down(&mut out, &user, &tab_state, cols as u16, 20);
                for line in String::from_utf8(out).unwrap().lines() {
                    // A wide character that does not fit leaves one cell.
                    let width = ansi_display_width(line);
                    assert_eq!(width, cols, "{line:?}");
                }
            }
        }
    }

    #[test]
    fn an_idle_cluster_is_not_blamed_on_the_filter() {
        let message = |users: Vec<UserAggregate>, reporting_hosts| {
            let aggregation = UserAggregationResult {
                users,
                reporting_hosts,
                total_hosts: 2,
            };
            let mut out = Vec::new();
            render_empty_message(&mut out, &aggregation, 120);
            String::from_utf8(out).unwrap()
        };
        assert!(message(vec![], 0).contains("No process data is available"));
        assert!(message(vec![], 2).contains("No processes are reported"));
        assert!(message(vec![aggregate("root", 1)], 2).contains("current filter"));
    }

    #[test]
    fn total_vram_in_the_banner_does_not_overflow() {
        let aggregation = UserAggregationResult {
            users: vec![aggregate("a", u64::MAX), aggregate("b", u64::MAX)],
            reporting_hosts: 1,
            total_hosts: 1,
        };
        let mut out = Vec::new();
        render_banner(&mut out, &aggregation, &UsersTabState::default(), 2, 120);
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("Total VRAM: 16.0 EiB"), "{out}");
    }

    #[test]
    fn format_bytes_renders_readable_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.00 KiB");
        assert_eq!(format_bytes(1024 * 1024), "1.00 MiB");
        assert!(format_bytes(1024u64.pow(3) * 384).starts_with("384"));
    }

    #[test]
    fn format_power_respects_zero_and_kw_boundary() {
        assert_eq!(format_power(0.0), "—");
        assert_eq!(format_power(-3.5), "—");
        assert_eq!(format_power(12.0), "12.0 W");
        assert!(format_power(999.0).ends_with("W"));
        assert!(format_power(1_500.0).contains("kW"));
    }

    #[test]
    fn format_gpu_range_collapses_consecutive_indices() {
        let mut s: std::collections::BTreeSet<u32> = Default::default();
        s.extend([0, 1, 2, 3, 5, 8, 9]);
        assert_eq!(format_gpu_range(&s), "0-3,5,8-9");
    }

    #[test]
    fn format_gpu_range_handles_empty_and_singletons() {
        let empty: std::collections::BTreeSet<u32> = Default::default();
        assert_eq!(format_gpu_range(&empty), "");
        let mut single: std::collections::BTreeSet<u32> = Default::default();
        single.insert(7);
        assert_eq!(format_gpu_range(&single), "7");
    }
}
