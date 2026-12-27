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

//! Frame content assembly operating on a `RenderSnapshot`.
//!
//! All methods here are pure functions: they read the snapshot and produce
//! a `String` (or write into a `BufferWriter`) without touching shared state.
//! This means the `AppState` mutex is not held during any of this work.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Write;

use crossterm::{
    queue,
    style::{Color, Print},
};

use crate::app_state::ConnectionStatus;
use crate::cli::ViewArgs;
use crate::device::ProcessInfo;
use crate::ui::activity_panel;
use crate::ui::buffer::BufferWriter;
use crate::ui::dashboard::{draw_dashboard_items, draw_system_view};
use crate::ui::gpu_sparkline_panel;
use crate::ui::layout::LayoutCalculator;
use crate::ui::local_details::{
    print_chassis_details, print_cpu_details, print_gpu_details, print_memory_details,
};
use crate::ui::local_header::draw_local_header_bar;
use crate::ui::renderer::{
    print_chassis_info, print_cpu_info, print_function_keys, print_gpu_info,
    print_loading_indicator, print_memory_info, print_mig_section, print_process_info,
    print_storage_info, print_vgpu_section,
};
use crate::ui::renderers::chassis_renderer::print_chassis_energy_row_for_host;
use crate::ui::renderers::gpu_renderer::print_gpu_diagnostic_rows;
use crate::ui::tabs::draw_tabs;
use crate::ui::tabs::{is_users_tab_active, row_is_on_host_tab};
use crate::ui::text::{display_width, marquee_offset, print_colored_text, truncate_to_width};
use crate::view::render_snapshot::RenderSnapshot;
use crate::view::view_cache::ViewCache;

/// Rows of the disconnection notice that may hold the cause.
const MAX_CAUSE_ROWS: usize = 4;

/// The host of the selected tab, when it is an SSH host without devices to
/// draw: one that is not connected, or connected but without a usable tool.
/// SSH mode does not go through `render_remote_devices` by default, so this
/// is checked ahead of the choice of pipeline.
fn ssh_host_with_notice(snapshot: &RenderSnapshot) -> Option<(&str, &ConnectionStatus)> {
    let host = snapshot.tabs.get(snapshot.current_tab)?;
    let status = snapshot.heavy.connection_status.get(host)?;
    let notice = !status.is_connected || status.last_error.is_some();
    (status.url.starts_with("ssh://") && notice).then_some((host, status))
}

/// Break `text` at spaces into at most `max_rows` rows of `width` characters.
/// A word longer than a row is split.
fn wrap_words(text: &str, width: usize, max_rows: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = vec![String::new()];
    let mut used = 0;
    for word in text.split_whitespace() {
        let word: Vec<char> = word.chars().collect();
        for (i, part) in word.chunks(width).enumerate() {
            if used > 0 && (i > 0 || used + 1 + part.len() > width) {
                rows.push(String::new());
                used = 0;
            }
            if let Some(row) = rows.last_mut() {
                if used > 0 {
                    row.push(' ');
                    used += 1;
                }
                row.extend(part);
                used += part.len();
            }
        }
        if rows.len() > max_rows {
            break;
        }
    }
    rows.truncate(max_rows);
    rows.retain(|row| !row.is_empty());
    rows
}

/// Stateless frame renderer that operates on a `RenderSnapshot`.
///
/// This struct holds no mutable state of its own. Each method takes an
/// immutable snapshot and returns the assembled frame content as a `String`.
pub struct FrameRenderer;

impl FrameRenderer {
    /// Render help popup content from the snapshot.
    pub fn render_help(snapshot: &RenderSnapshot, args: &ViewArgs, cols: u16, rows: u16) -> String {
        let is_remote = args.hosts.is_some() || args.hostfile.is_some();
        crate::ui::help::generate_help_popup_content(cols, rows, snapshot, is_remote)
    }

    /// Render the alert history panel (`A` key). Lists the most recent
    /// transitions newest-first with their timestamp, host, rule, and
    /// transition.
    pub fn render_alert_panel(snapshot: &RenderSnapshot, cols: u16, rows: u16) -> String {
        let mut buffer = BufferWriter::new();
        let width = cols as usize;
        let title = "Alert History (press A or ESC to close)";
        let header = format!(" {title:<width$}");
        print_colored_text(
            &mut buffer,
            &header,
            Color::Black,
            Some(Color::Yellow),
            None,
        );
        queue!(buffer, Print("\r\n")).unwrap();
        if snapshot.heavy.alert_history.is_empty() {
            let msg = "No alert transitions yet. Thresholds are configured — keep \
                      monitoring.";
            print_colored_text(&mut buffer, msg, Color::DarkGrey, None, None);
            queue!(buffer, Print("\r\n")).unwrap();
        } else {
            let limit = (rows as usize).saturating_sub(3).max(1);
            for t in snapshot.heavy.alert_history.iter().take(limit) {
                let ts = t.timestamp.strftime("%H:%M:%S").to_string();
                let line = format!("  {ts}  {msg}", msg = t.message);
                let color = match t.to {
                    crate::ui::alerts::AlertLevel::Crit => Color::Red,
                    crate::ui::alerts::AlertLevel::Warn => Color::Yellow,
                    crate::ui::alerts::AlertLevel::Ok => Color::Green,
                };
                print_colored_text(&mut buffer, &line, color, None, None);
                queue!(buffer, Print("\r\n")).unwrap();
            }
        }
        buffer.get_buffer().to_string()
    }

    /// Render loading screen content from the snapshot.
    pub fn render_loading(
        snapshot: &RenderSnapshot,
        is_remote: bool,
        cols: u16,
        rows: u16,
    ) -> String {
        let mut buffer = BufferWriter::new();
        print_function_keys(&mut buffer, cols, rows, snapshot, is_remote);
        print_loading_indicator(
            &mut buffer,
            cols,
            rows,
            snapshot.frame_counter,
            &snapshot.startup_status_lines,
        );
        buffer.get_buffer().to_string()
    }

    /// Render main content (the primary monitoring view) from the snapshot.
    ///
    /// When a `ViewCache` is provided, pre-computed sorted/filtered indices
    /// are used instead of re-sorting and re-filtering on every frame.
    /// Render the main TUI view.
    ///
    /// Returns `(content, visible_process_rows)` where `visible_process_rows`
    /// is the actual number of process rows that fit on screen. The caller
    /// should store this value so the event handler can scroll correctly.
    pub fn render_main(
        snapshot: &RenderSnapshot,
        args: &ViewArgs,
        cols: u16,
        rows: u16,
        cache: Option<&ViewCache>,
    ) -> (String, usize) {
        let width = cols as usize;
        let mut buffer = BufferWriter::new();

        // Write time/date header to buffer first
        let current_time = jiff::ZonedDateTime::now()
            .strftime("%Y-%m-%d %H:%M:%S")
            .to_string();
        let version = env!("CARGO_PKG_VERSION");
        let header_text = format!("all-smi - {current_time}");
        let version_text = format!("v{version}");

        // Get runtime environment info
        let runtime_shield =
            if let Some((name, color)) = snapshot.heavy.runtime_environment.display_info() {
                let shield_content = format!(" {name} ");
                let shield_len = shield_content.len();
                Some((shield_content, color, shield_len))
            } else {
                None
            };

        // Calculate spacing to right-align version, accounting for runtime shield
        let total_width = cols as usize;
        let runtime_shield_len = runtime_shield
            .as_ref()
            .map(|(_, _, len)| len + 1)
            .unwrap_or(0);
        let content_length = header_text.len() + runtime_shield_len + version_text.len();
        let spacing = if total_width > content_length {
            " ".repeat(total_width - content_length)
        } else {
            " ".to_string()
        };

        // Print header with runtime environment shield
        print_colored_text(&mut buffer, &header_text, Color::White, None, None);

        if let Some((shield_content, shield_color, _)) = runtime_shield {
            print_colored_text(&mut buffer, " ", Color::White, None, None);
            print_colored_text(
                &mut buffer,
                &shield_content,
                Color::Black,
                Some(shield_color),
                None,
            );
        }

        print_colored_text(
            &mut buffer,
            &format!("{spacing}{version_text}\r\n"),
            Color::White,
            None,
            None,
        );

        // Keep the established chrome mode independent of this rendering-only
        // option. In particular, storage-free Users/Topology tabs and help must
        // not gain different function keys merely because storage is hidden.
        let chrome_is_remote = args.hosts.is_some() || args.hostfile.is_some();

        // SSH and replay do not populate the HTTP host arguments. The opt-in
        // hidden path can use AppState to select their remote device/layout
        // pipeline without changing their existing chrome when the flag is off.
        let render_remote_devices =
            chrome_is_remote || (args.hide_storage && !snapshot.is_local_mode);

        // Cluster Overview, dashboard items, and the tabs row are only meaningful
        // when monitoring multiple remote hosts. `is_local_mode` is false the moment
        // any --hosts / --hostfile argument is supplied (see the assignment sites in
        // `src/view/runner.rs::run_view_mode` / `run_local_mode`), so a single remote
        // host still shows these widgets.
        //
        // In local mode we show the compact two-line host summary bar instead.
        if snapshot.is_local_mode {
            draw_local_header_bar(&mut buffer, snapshot, cols);

            // Activity panel: CPU per-core bars (left) + GPU sparklines (right)
            if activity_panel::should_show_panel(cols) {
                gpu_sparkline_panel::render_combined_activity_panel(
                    &mut buffer,
                    snapshot,
                    &snapshot.heavy.cpu_info,
                    width,
                    rows,
                );
            }
        } else {
            // Write remaining header content to buffer
            print_colored_text(&mut buffer, "Cluster Overview\r\n", Color::Cyan, None, None);
            draw_system_view(&mut buffer, snapshot, cols);

            draw_dashboard_items(&mut buffer, snapshot, cols);
            draw_tabs(&mut buffer, snapshot, cols);
        }

        // Users tab (issue #189) owns its own section and skips the
        // normal GPU / chassis / device pipeline.  The tab is only
        // present in remote / replay mode; local mode never inserts
        // the `"Users"` entry into `AppState::tabs`.
        if is_users_tab_active(snapshot) {
            // Budget: rows minus function-key footer minus the 4-row
            // heading we already printed above.
            let heading_rows = buffer.line_count() as u16;
            let avail = rows.saturating_sub(heading_rows).saturating_sub(1).max(1);
            crate::ui::renderers::user_renderer::render_users_tab(
                &mut buffer,
                &snapshot.users_aggregation,
                &snapshot.users_visible_order,
                &snapshot.users_tab_state,
                &snapshot.heavy.remote_process_info,
                cols,
                avail,
            );
            print_function_keys(&mut buffer, cols, rows, snapshot, chrome_is_remote);
            return (buffer.get_buffer().to_string(), 0);
        }

        // Topology tab (issue #190): similar short-circuit — owns the
        // body of the frame, emits its own header, and skips the normal
        // GPU / chassis / device pipeline.
        if is_topology_tab_selected(snapshot) {
            let target_host = topology_target_host(snapshot);
            crate::ui::renderers::topology_renderer::render_topology_tab(
                &mut buffer,
                &snapshot.heavy.gpu_info,
                &target_host,
                snapshot.topology_view_mode,
                cols,
                rows,
            );
            print_function_keys(&mut buffer, cols, rows, snapshot, chrome_is_remote);
            return (buffer.get_buffer().to_string(), 0);
        }

        // Render chassis information (node-level metrics)
        Self::render_chassis_section(&mut buffer, snapshot, width, cache);

        // Render GPU information
        Self::render_gpu_section(&mut buffer, snapshot, args, cols, rows, cache);

        // Render other device information based on mode
        let visible_process_rows = if let Some((host, status)) = ssh_host_with_notice(snapshot) {
            Self::render_disconnection_notification(&mut buffer, host, width, Some(status));
            0
        } else if render_remote_devices {
            Self::render_remote_devices(&mut buffer, snapshot, args, width, cache);
            0
        } else {
            Self::render_local_devices(&mut buffer, snapshot, args, cols, rows, cache)
        };

        // Add function keys to main content view
        print_function_keys(&mut buffer, cols, rows, snapshot, chrome_is_remote);

        (buffer.get_buffer().to_string(), visible_process_rows)
    }

    fn render_gpu_section(
        buffer: &mut BufferWriter,
        snapshot: &RenderSnapshot,
        args: &ViewArgs,
        cols: u16,
        rows: u16,
        cache: Option<&ViewCache>,
    ) {
        // Use cached sorted indices when available, otherwise fall back to
        // the previous per-frame filter + sort path.
        let cached_indices;
        let fallback_indices;
        let display_indices: &[usize] = if let Some(indices) = cache.and_then(|c| c.gpu_indices()) {
            cached_indices = indices;
            cached_indices
        } else {
            // Fallback: filter + sort inline (only reached when cache is None).
            // Use .get() to guard against out-of-bounds current_tab.
            let mut indices: Vec<usize> =
                if let Some(tab_name) = snapshot.tabs.get(snapshot.current_tab) {
                    if tab_name == "All" {
                        (0..snapshot.heavy.gpu_info.len()).collect()
                    } else {
                        snapshot
                            .heavy
                            .gpu_info
                            .iter()
                            .enumerate()
                            .filter(|(_, info)| info.host_id == *tab_name)
                            .map(|(i, _)| i)
                            .collect()
                    }
                } else {
                    // Out-of-bounds tab index: show all (defensive)
                    (0..snapshot.heavy.gpu_info.len()).collect()
                };
            indices.sort_by(|&a, &b| {
                snapshot
                    .sort_criteria
                    .sort_gpus(&snapshot.heavy.gpu_info[a], &snapshot.heavy.gpu_info[b])
            });
            fallback_indices = indices;
            &fallback_indices
        };

        // Same layout calculation the event handler runs on the live state,
        // so paging and the rendered GPU count agree.
        let content_area = LayoutCalculator::calculate_content_area(snapshot, cols, rows);
        let gpu_display_params =
            LayoutCalculator::calculate_gpu_display_params(snapshot, args, &content_area);
        let max_gpu_items = gpu_display_params.max_items;

        // Display GPUs with scrolling
        let start_gpu_index = snapshot.gpu_scroll_offset;
        let end_gpu_index = (start_gpu_index + max_gpu_items).min(display_indices.len());

        // O(1) uuid -> index maps for vGPU and MIG matching. The view cache
        // rebuilds them once per data version; without a cache (tests) they
        // are built for this frame only.
        let fallback_lookups;
        let (vgpu_lookup, mig_lookup) = match cache.and_then(|c| c.device_lookups()) {
            Some(lookups) => (&*lookups.vgpu, &*lookups.mig),
            None => {
                fallback_lookups = (
                    build_vgpu_lookup(&snapshot.heavy.vgpu_info),
                    build_mig_lookup(&snapshot.heavy.mig_info),
                );
                (&fallback_lookups.0, &fallback_lookups.1)
            }
        };

        for (i, &gpu_idx) in display_indices
            .iter()
            .enumerate()
            .skip(start_gpu_index)
            .take(end_gpu_index.saturating_sub(start_gpu_index))
        {
            let gpu_info = &snapshot.heavy.gpu_info[gpu_idx];
            let device_name_scroll_offset =
                marquee_offset(snapshot.frame_counter, display_width(&gpu_info.name));
            let hostname_scroll_offset =
                marquee_offset(snapshot.frame_counter, display_width(&gpu_info.hostname));

            // Filter matching (issue #186). Non-matching rows are dimmed
            // by default and hidden when `filter_hide_nonmatching` is on.
            let matched = crate::ui::filter_dsl::apply(snapshot.filter_query.as_ref(), gpu_info);
            if !matched && snapshot.filter_hide_nonmatching {
                continue;
            }

            // Border-flash support: when this GPU has a pending alert
            // flash we prefix/postfix the row with red marker characters.
            // The marker blinks at 1 Hz from wall time, independent of the
            // render rate.
            let flashing = snapshot.heavy.alerter.flash_visible(gpu_info.uuid.as_str());

            if matched && !flashing {
                // Fast path: no filter mismatch, no flash — emit directly.
                if snapshot.is_local_mode {
                    print_gpu_details(buffer, gpu_info, cols as usize);
                    print_gpu_diagnostic_rows(buffer, gpu_info, cols as usize);
                } else {
                    print_gpu_info(
                        buffer,
                        i,
                        gpu_info,
                        cols as usize,
                        device_name_scroll_offset,
                        hostname_scroll_offset,
                        true,
                    );
                }
                if let Some(vgpu_host) =
                    lookup_vgpu_host(vgpu_lookup, &snapshot.heavy.vgpu_info, gpu_info)
                {
                    print_vgpu_section(buffer, vgpu_host, cols as usize);
                }
                if let Some(mig_host) =
                    lookup_mig_gpu(mig_lookup, &snapshot.heavy.mig_info, gpu_info)
                {
                    print_mig_section(buffer, mig_host, cols as usize);
                }
            } else {
                // Render into a scratch buffer so we can post-process
                // (dim for filter-mismatch, prefix for flash) before the
                // bytes reach the main output.
                let mut scratch = BufferWriter::new();
                if snapshot.is_local_mode {
                    print_gpu_details(&mut scratch, gpu_info, cols as usize);
                    print_gpu_diagnostic_rows(&mut scratch, gpu_info, cols as usize);
                } else {
                    print_gpu_info(
                        &mut scratch,
                        i,
                        gpu_info,
                        cols as usize,
                        device_name_scroll_offset,
                        hostname_scroll_offset,
                        true,
                    );
                }
                if let Some(vgpu_host) =
                    lookup_vgpu_host(vgpu_lookup, &snapshot.heavy.vgpu_info, gpu_info)
                {
                    print_vgpu_section(&mut scratch, vgpu_host, cols as usize);
                }
                if let Some(mig_host) =
                    lookup_mig_gpu(mig_lookup, &snapshot.heavy.mig_info, gpu_info)
                {
                    print_mig_section(&mut scratch, mig_host, cols as usize);
                }

                let raw = scratch.get_buffer().to_string();
                let processed = if !matched {
                    crate::ui::renderers::dim::dim_ansi(&raw)
                } else {
                    raw
                };

                if flashing {
                    // Cheap border marker: bright red `!` in the first
                    // column of every line of the GPU block for 2 s.
                    let marker = "\x1b[1;31m!\x1b[0m ";
                    let with_marker = processed
                        .split_inclusive('\n')
                        .map(|line| format!("{marker}{line}"))
                        .collect::<String>();
                    write!(buffer, "{with_marker}").ok();
                } else {
                    write!(buffer, "{processed}").ok();
                }
            }
        }
    }

    fn render_chassis_section(
        buffer: &mut BufferWriter,
        snapshot: &RenderSnapshot,
        width: usize,
        cache: Option<&ViewCache>,
    ) {
        if snapshot.heavy.chassis_info.is_empty() {
            return;
        }

        // Use cached chassis indices when available
        if let Some(hd) = cache.and_then(|c| c.host_device_indices()) {
            if hd.chassis_indices.is_empty() {
                return;
            }
            for (i, &idx) in hd.chassis_indices.iter().enumerate() {
                let chassis = &snapshot.heavy.chassis_info[idx];
                let hostname_scroll_offset =
                    marquee_offset(snapshot.frame_counter, display_width(&chassis.hostname));
                if snapshot.is_local_mode {
                    print_chassis_details(buffer, chassis, width);
                } else {
                    print_chassis_info(buffer, i, chassis, width, hostname_scroll_offset);
                }
                // Energy session + cost row (issue #191). Self-hides
                // when no chassis samples have been recorded yet.
                let energy_host = if snapshot.is_local_mode {
                    &chassis.hostname
                } else {
                    &chassis.host_id
                };
                print_chassis_energy_row_for_host(
                    buffer,
                    snapshot.heavy.energy.integrator(),
                    &snapshot.energy_config,
                    energy_host,
                );
            }
            return;
        }

        // Fallback: filter inline (only reached when cache is None)
        let chassis_to_display: Vec<_> = if snapshot.is_local_mode {
            snapshot.heavy.chassis_info.iter().collect()
        } else if snapshot.current_tab == 0 {
            return;
        } else if snapshot.current_tab < snapshot.tabs.len() {
            let current_host = &snapshot.tabs[snapshot.current_tab];
            snapshot
                .heavy
                .chassis_info
                .iter()
                .filter(|c| row_is_on_host_tab(current_host, &c.host_id, &c.hostname))
                .collect()
        } else {
            snapshot.heavy.chassis_info.iter().collect()
        };

        for (i, chassis) in chassis_to_display.iter().enumerate() {
            let hostname_scroll_offset =
                marquee_offset(snapshot.frame_counter, display_width(&chassis.hostname));
            if snapshot.is_local_mode {
                print_chassis_details(buffer, chassis, width);
            } else {
                print_chassis_info(buffer, i, chassis, width, hostname_scroll_offset);
            }
            // Energy session + cost row (issue #191). Self-hides when no
            // chassis samples have been recorded yet.
            let energy_host = if snapshot.is_local_mode {
                &chassis.hostname
            } else {
                &chassis.host_id
            };
            print_chassis_energy_row_for_host(
                buffer,
                snapshot.heavy.energy.integrator(),
                &snapshot.energy_config,
                energy_host,
            );
        }
    }

    fn render_remote_devices(
        buffer: &mut BufferWriter,
        snapshot: &RenderSnapshot,
        args: &ViewArgs,
        width: usize,
        cache: Option<&ViewCache>,
    ) {
        if snapshot.current_tab == 0 || snapshot.current_tab >= snapshot.tabs.len() {
            return;
        }

        let current_hostname = &snapshot.tabs[snapshot.current_tab];

        // Tab names are the configured identifiers that key the status map. A
        // name a host reports for itself must not select a status (#576).
        if let Some(status) = snapshot.heavy.connection_status.get(current_hostname)
            && !status.is_connected
        {
            Self::render_disconnection_notification(buffer, current_hostname, width, Some(status));
            return;
        }

        // Resolve host-device indices: use cache when available, otherwise
        // build a temporary index list from an inline filter.
        let fallback_cpu;
        let fallback_mem;
        let fallback_stor;
        let (cpu_idx, mem_idx, stor_idx) = if let Some(hd) =
            cache.and_then(|c| c.host_device_indices())
        {
            (
                hd.cpu_indices.as_slice(),
                hd.memory_indices.as_slice(),
                hd.storage_indices.as_slice(),
            )
        } else {
            fallback_cpu =
                Self::filter_indices(&snapshot.heavy.cpu_info, |c| c.host_id == *current_hostname);
            fallback_mem = Self::filter_indices(&snapshot.heavy.memory_info, |m| {
                m.host_id == *current_hostname
            });
            fallback_stor = Self::filter_indices(&snapshot.heavy.storage_info, |s| {
                s.host_id == *current_hostname
            });
            (
                fallback_cpu.as_slice(),
                fallback_mem.as_slice(),
                fallback_stor.as_slice(),
            )
        };

        // CPU
        for (i, &idx) in cpu_idx.iter().enumerate() {
            let cpu_info = &snapshot.heavy.cpu_info[idx];
            let cpu_name_scroll_offset =
                marquee_offset(snapshot.frame_counter, display_width(&cpu_info.cpu_model));
            let hostname_scroll_offset =
                marquee_offset(snapshot.frame_counter, display_width(&cpu_info.hostname));
            print_cpu_info(
                buffer,
                i,
                cpu_info,
                width,
                false,
                cpu_name_scroll_offset,
                hostname_scroll_offset,
                true,
            );
        }

        // Memory
        for (i, &idx) in mem_idx.iter().enumerate() {
            let memory_info = &snapshot.heavy.memory_info[idx];
            let hostname_scroll_offset =
                marquee_offset(snapshot.frame_counter, display_width(&memory_info.hostname));
            print_memory_info(buffer, i, memory_info, width, hostname_scroll_offset, true);
        }

        // Storage with scroll offset
        if !args.hide_storage {
            for (i, &idx) in stor_idx
                .iter()
                .skip(snapshot.storage_scroll_offset)
                .take(10)
                .enumerate()
            {
                let storage_info = &snapshot.heavy.storage_info[idx];
                let hostname_scroll_offset = marquee_offset(
                    snapshot.frame_counter,
                    display_width(&storage_info.hostname),
                );
                print_storage_info(buffer, i, storage_info, width, hostname_scroll_offset, true);
            }
        }
    }

    /// Collect indices of elements matching a predicate.
    fn filter_indices<T>(items: &[T], predicate: impl Fn(&T) -> bool) -> Vec<usize> {
        items
            .iter()
            .enumerate()
            .filter(|(_, item)| predicate(item))
            .map(|(i, _)| i)
            .collect()
    }

    /// The error in `status` names what the operator has to fix (a rejected
    /// key, a token that must not be sent), and the TUI has no log that would
    /// show it.
    fn render_disconnection_notification(
        buffer: &mut BufferWriter,
        hostname: &str,
        width: usize,
        status: Option<&ConnectionStatus>,
    ) {
        writeln!(buffer).unwrap();
        writeln!(buffer).unwrap();

        let box_width = width.saturating_sub(4).min(60);
        // Ensure minimum box width for the border characters
        if box_width < 6 {
            return;
        }
        let margin = width.saturating_sub(box_width) / 2;
        let margin_str = " ".repeat(margin);

        let state = status.map(|s| (s.is_connected, s.connection_state.as_deref()));
        let (title, accent, no_cause) = match state {
            Some((true, _)) => ("NO DEVICE DATA", Color::Yellow, ""),
            Some((_, Some("connecting"))) => {
                ("CONNECTING", Color::Yellow, "Waiting for the first result")
            }
            _ => (
                "CONNECTION LOST",
                Color::Red,
                "Unable to retrieve node information",
            ),
        };

        // Top border
        write!(buffer, "{margin_str}").unwrap();
        print_colored_text(buffer, "\u{250c}", accent, None, None);
        print_colored_text(
            buffer,
            &"\u{2500}".repeat(box_width.saturating_sub(2)),
            accent,
            None,
            None,
        );
        print_colored_text(buffer, "\u{2510}", accent, None, None);
        writeln!(buffer).unwrap();

        // Inner width available for text content (between "| " and " |")
        let inner_width = box_width.saturating_sub(4);

        // Content rows: title, blank, hostname, status or cause, blank
        let node = format!("Node: {hostname}");
        // `mark_failure` has made the text safe to print.
        let cause = status
            .and_then(|s| s.last_error.as_deref())
            .map(|e| wrap_words(e, inner_width, MAX_CAUSE_ROWS))
            .unwrap_or_default();
        let mut rows: Vec<(&str, Color)> =
            vec![(title, accent), ("", Color::White), (&node, Color::Yellow)];
        if cause.is_empty() {
            rows.push((no_cause, Color::DarkGrey));
        }
        rows.extend(cause.iter().map(|row| (row.as_str(), Color::White)));
        rows.push(("", Color::White));
        for &(text, color) in &rows {
            write!(buffer, "{margin_str}").unwrap();
            if text.is_empty() {
                // Empty row
                print_colored_text(buffer, "\u{2502}", accent, None, None);
                print_colored_text(
                    buffer,
                    &" ".repeat(box_width.saturating_sub(2)),
                    Color::White,
                    None,
                    None,
                );
                print_colored_text(buffer, "\u{2502}", accent, None, None);
            } else {
                // Truncate text if it exceeds available inner width
                let display_text = truncate_to_width(text, inner_width);
                let text_width = display_width(&display_text);
                let pad_left = inner_width.saturating_sub(text_width) / 2;
                let pad_right = inner_width.saturating_sub(pad_left + text_width);
                print_colored_text(buffer, "\u{2502} ", accent, None, None);
                print_colored_text(buffer, &" ".repeat(pad_left), Color::White, None, None);
                print_colored_text(buffer, &display_text, color, None, None);
                print_colored_text(buffer, &" ".repeat(pad_right), Color::White, None, None);
                print_colored_text(buffer, " \u{2502}", accent, None, None);
            }
            writeln!(buffer).unwrap();
        }

        // Bottom border
        write!(buffer, "{margin_str}").unwrap();
        print_colored_text(buffer, "\u{2514}", accent, None, None);
        print_colored_text(
            buffer,
            &"\u{2500}".repeat(box_width.saturating_sub(2)),
            accent,
            None,
            None,
        );
        print_colored_text(buffer, "\u{2518}", accent, None, None);
        writeln!(buffer).unwrap();
    }

    /// Returns the number of visible process rows for event handler scroll calculation.
    fn render_local_devices(
        buffer: &mut BufferWriter,
        snapshot: &RenderSnapshot,
        args: &ViewArgs,
        cols: u16,
        rows: u16,
        cache: Option<&ViewCache>,
    ) -> usize {
        let width = cols as usize;

        // The header owns live CPU values and the Activity panel owns
        // utilization history, so this row is inventory-only.
        for cpu_info in &snapshot.heavy.cpu_info {
            print_cpu_details(buffer, cpu_info, width);
        }

        // Host RAM used/total is already in the summary. Swap pressure is
        // separate information and appears only when swap exists.
        for memory_info in &snapshot.heavy.memory_info {
            print_memory_details(buffer, memory_info, width);
        }

        // Storage information for local mode
        if !args.hide_storage {
            for (i, storage_info) in snapshot.heavy.storage_info.iter().enumerate() {
                // Local rows hide the hostname, so nothing scrolls here.
                print_storage_info(buffer, i, storage_info, width, 0, false);
            }
        }

        // Process information for local mode (if available)
        if !snapshot.heavy.process_info.is_empty() {
            let lines_used = buffer.line_count();

            // Add a blank line before process list
            queue!(buffer, Print("\r\n")).unwrap();

            // Reserve 1 line for function keys at the bottom
            let function_key_rows = 1;

            let available_rows = rows.saturating_sub(
                u16::try_from(lines_used + 1 + function_key_rows).unwrap_or(u16::MAX),
            );

            // Calculate actual visible process rows (must match process_renderer logic)
            // RESERVED_HEADER_ROWS = 4 ("Processes:" title, column header, separator, blank)
            // footer_rows = 2 ("Showing..." + "Active..." stats)
            let visible = (available_rows as usize).saturating_sub(4 + 2);

            // Current user for process coloring (resolved once per session).
            let current_user = current_username();

            // Use cached GPU-filtered process list when available, avoiding
            // a per-frame clone of the entire process vector.
            let base_processes: Cow<'_, [ProcessInfo]> =
                if let Some(pl) = cache.and_then(|c| c.process_display_list()) {
                    match &pl.filtered {
                        Some(filtered) => Cow::Borrowed(filtered.as_slice()),
                        None => Cow::Borrowed(&snapshot.heavy.process_info),
                    }
                } else if snapshot.gpu_filter_enabled {
                    // Fallback: filter inline (only when cache is None)
                    Cow::Owned(
                        snapshot
                            .heavy
                            .process_info
                            .iter()
                            .filter(|p| p.used_memory > 0)
                            .cloned()
                            .collect(),
                    )
                } else {
                    Cow::Borrowed(&snapshot.heavy.process_info)
                };

            // Issue #186: also narrow by the interactive filter query. In
            // hide-non-matching mode this removes non-matches; otherwise
            // we leave the list as-is (process rows have far less real
            // estate than GPU rows so dimming them is less useful).
            let processes_to_display: Cow<'_, [ProcessInfo]> = if snapshot.filter_hide_nonmatching
                && let Some(expr) = snapshot.filter_query.as_ref()
            {
                Cow::Owned(
                    base_processes
                        .iter()
                        .filter(|p| crate::ui::filter_dsl::apply(Some(expr), *p))
                        .cloned()
                        .collect(),
                )
            } else {
                base_processes
            };

            print_process_info(
                buffer,
                &processes_to_display,
                snapshot.selected_process_index,
                snapshot.start_index,
                available_rows,
                cols,
                snapshot.process_horizontal_scroll_offset,
                current_user,
                &snapshot.sort_criteria,
                &snapshot.sort_direction,
            );

            return visible;
        }
        0
    }
}

/// Name of the effective user, used to highlight the operator's own
/// processes. The effective uid cannot change during a session, and the
/// lookup goes through NSS (a passwd read, or a network round trip under
/// sssd/LDAP), so it is resolved once instead of on every frame.
fn current_username() -> &'static str {
    static CURRENT_USER: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CURRENT_USER.get_or_init(|| whoami::username().unwrap_or_default())
}

/// True when the snapshot's current tab is the per-host Topology tab
/// (issue #190).
fn is_topology_tab_selected(snapshot: &RenderSnapshot) -> bool {
    snapshot
        .tabs
        .get(snapshot.current_tab)
        .map(|t| t == crate::ui::tabs::TOPOLOGY_TAB_NAME)
        .unwrap_or(false)
}

/// Pick the host to display in the Topology tab.
///
/// When the operator last pointed at a specific host tab (e.g. "node-03"),
/// we stash its name in `snapshot.topology_last_host_tab`. The Topology
/// tab itself has no host, so we have to derive one:
///
/// * In local mode the lone known host (or empty string ⇒ "(local)") is
///   returned.
/// * In remote mode we first honour the operator's remembered selection
///   (still present in the tab strip), falling back to the first host tab
///   if the remembered tab is absent or stale.
fn topology_target_host(snapshot: &RenderSnapshot) -> String {
    if snapshot.is_local_mode {
        return snapshot
            .heavy
            .gpu_info
            .first()
            .map(|g| g.host_id.clone())
            .unwrap_or_default();
    }
    // Remote mode: honour the operator's last-selected host tab when it
    // is still in the tab strip.
    if let Some(last) = snapshot.topology_last_host_tab.as_ref()
        && snapshot.tabs.iter().any(|t| t == last)
    {
        return last.clone();
    }
    // Fall through: first host-shaped tab after the reserved entries.
    for tab in &snapshot.tabs {
        if tab != "All"
            && tab != crate::ui::tabs::USERS_TAB_NAME
            && tab != crate::ui::tabs::TOPOLOGY_TAB_NAME
        {
            return tab.clone();
        }
    }
    String::new()
}

/// Locate the [`crate::device::VgpuHostInfo`] record matching a given GPU row.
///
/// Build an O(1) lookup map from `gpu_uuid` to index in the vGPU info slice.
/// The view cache calls this once per data version.
pub(crate) fn build_vgpu_lookup(
    vgpu_info: &[crate::device::VgpuHostInfo],
) -> HashMap<String, usize> {
    let mut map = HashMap::with_capacity(vgpu_info.len());
    for (i, host) in vgpu_info.iter().enumerate() {
        map.entry(host.gpu_uuid.clone()).or_insert(i);
    }
    map
}

/// Build an O(1) lookup map from `gpu_uuid` to index in the MIG info slice.
/// The view cache calls this once per data version.
pub(crate) fn build_mig_lookup(mig_info: &[crate::device::MigGpuInfo]) -> HashMap<String, usize> {
    let mut map = HashMap::with_capacity(mig_info.len());
    for (i, host) in mig_info.iter().enumerate() {
        map.entry(host.gpu_uuid.clone()).or_insert(i);
    }
    map
}

/// O(1) vGPU host lookup by UUID with hostname+gpu_name fallback.
///
/// Matching precedence:
/// 1. Exact `gpu_uuid` match via HashMap (authoritative, O(1)).
/// 2. Fallback: same `hostname` + matching `gpu_name` — used when UUID
///    propagation is missing (e.g. remote mode with incomplete metrics).
///    This path is a rare linear scan only hit for entries not found by UUID.
///
/// Returns `None` when no match is found, which keeps the vGPU section from
/// appearing under unrelated GPU rows.
fn lookup_vgpu_host<'a>(
    lookup: &HashMap<String, usize>,
    vgpu_info: &'a [crate::device::VgpuHostInfo],
    gpu: &crate::device::GpuInfo,
) -> Option<&'a crate::device::VgpuHostInfo> {
    if let Some(&idx) = lookup.get(gpu.uuid.as_str())
        && let Some(info) = vgpu_info.get(idx)
    {
        return Some(info);
    }
    // Fallback: hostname + gpu_name linear scan for entries without UUID match.
    vgpu_info
        .iter()
        .find(|v| v.hostname == gpu.hostname && v.gpu_name == gpu.name)
}

/// O(1) MIG GPU lookup by UUID with hostname+gpu_name fallback.
///
/// Same precedence as [`lookup_vgpu_host`]:
/// 1. Exact `gpu_uuid` match via HashMap (authoritative, O(1)).
/// 2. Fallback: same `hostname` + matching `gpu_name` — used when UUID
///    propagation is missing (e.g. remote mode with incomplete metrics).
///
/// Returns `None` when no match is found, keeping the MIG section from
/// appearing under unrelated GPU rows.
fn lookup_mig_gpu<'a>(
    lookup: &HashMap<String, usize>,
    mig_info: &'a [crate::device::MigGpuInfo],
    gpu: &crate::device::GpuInfo,
) -> Option<&'a crate::device::MigGpuInfo> {
    if let Some(&idx) = lookup.get(gpu.uuid.as_str())
        && let Some(info) = mig_info.get(idx)
    {
        return Some(info);
    }
    // Fallback: hostname + gpu_name linear scan for entries without UUID match.
    mig_info
        .iter()
        .find(|m| m.hostname == gpu.hostname && m.gpu_name == gpu.name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_state::AppState;
    use crate::device::MemoryInfo;
    use crate::storage::StorageInfo;
    use crate::view::render_snapshot::{HeavyCache, RenderSnapshot};

    fn make_local_args() -> ViewArgs {
        ViewArgs::empty()
    }

    fn make_snapshot() -> RenderSnapshot {
        let mut state = AppState::new();
        RenderSnapshot::capture(&mut state, &mut HeavyCache::default())
    }

    #[test]
    fn connection_lost_box_stays_rectangular_for_a_wide_host_name() {
        for hostname in ["node-1", "서울-서버", &"긴이름".repeat(20)] {
            for width in [20, 41, 100] {
                let mut buffer = BufferWriter::new();
                FrameRenderer::render_disconnection_notification(
                    &mut buffer,
                    hostname,
                    width,
                    None,
                );
                let box_width = (width - 4).min(60);
                for line in buffer.get_buffer().lines().skip(2) {
                    assert_eq!(
                        crate::ui::text::ansi_display_width(line),
                        (width - box_width) / 2 + box_width,
                        "{hostname} at {width}: {line:?}"
                    );
                }
            }
        }
    }

    fn make_storage(host_id: &str, index: u32) -> StorageInfo {
        StorageInfo {
            mount_point: format!("/hidden-mount-{index}"),
            total_bytes: 1_000_000_000,
            available_bytes: 500_000_000,
            host_id: host_id.to_string(),
            hostname: host_id.to_string(),
            index,
        }
    }

    fn make_process(pid: u32) -> ProcessInfo {
        ProcessInfo {
            device_id: 0,
            device_uuid: String::new(),
            pid,
            process_name: format!("worker-{pid}"),
            used_memory: 0,
            cpu_percent: 12.5,
            memory_percent: 1.0,
            memory_rss: 1024,
            memory_vms: 2048,
            user: "test-user".into(),
            state: "R".into(),
            start_time: "00:00".into(),
            cpu_time: 1,
            command: format!("worker-{pid} --train"),
            ppid: 1,
            threads: 1,
            uses_gpu: false,
            priority: 20,
            nice_value: 0,
            gpu_utilization: 0.0,
        }
    }

    fn make_memory(host_id: &str) -> MemoryInfo {
        MemoryInfo {
            index: 0,
            host_id: host_id.into(),
            hostname: host_id.into(),
            instance: host_id.into(),
            total_bytes: 16 * 1024 * 1024 * 1024,
            used_bytes: 8 * 1024 * 1024 * 1024,
            available_bytes: 8 * 1024 * 1024 * 1024,
            free_bytes: 8 * 1024 * 1024 * 1024,
            buffers_bytes: 0,
            cached_bytes: 0,
            swap_total_bytes: 0,
            swap_used_bytes: 0,
            swap_free_bytes: 0,
            utilization: 50.0,
            time: String::new(),
        }
    }

    #[test]
    fn hidden_local_storage_reclaims_process_rows_and_keeps_footer_visible() {
        let mut state = AppState::new();
        state.process_info = (1..=20).map(make_process).collect();
        state.storage_info = (0..50)
            .map(|index| make_storage("localhost", index))
            .collect();
        let snapshot = RenderSnapshot::capture(&mut state, &mut HeavyCache::default());
        let mut args = make_local_args();
        args.hide_storage = true;

        let (content, visible_process_rows) =
            FrameRenderer::render_main(&snapshot, &args, 120, 40, None);

        assert!(visible_process_rows > 0, "process rows were not reclaimed");
        let visible_rows: Vec<&str> = content.lines().take(40).collect();
        assert_eq!(visible_rows.len(), 40, "frame did not fill the viewport");
        assert!(
            visible_rows.iter().any(|row| row.contains("worker-")),
            "no process data row landed in the viewport"
        );
        assert!(
            visible_rows
                .last()
                .is_some_and(|row| row.contains("h:Help")),
            "function-key footer did not land on the final viewport row"
        );
        assert!(!content.contains("Disk "), "storage label remained");
        assert!(!content.contains("hidden-mount"), "storage mount remained");

        args.hide_storage = false;
        let (default_content, _) = FrameRenderer::render_main(&snapshot, &args, 120, 40, None);
        assert!(
            default_content.contains("Disk "),
            "default storage display changed"
        );
    }

    #[test]
    fn hidden_local_render_is_identical_with_zero_or_many_disks() {
        let mut empty_state = AppState::new();
        empty_state.process_info = (1..=5).map(make_process).collect();
        let empty_snapshot = RenderSnapshot::capture(&mut empty_state, &mut HeavyCache::default());

        let mut many_state = AppState::new();
        many_state.process_info = (1..=5).map(make_process).collect();
        many_state.storage_info = (0..50)
            .map(|index| make_storage("localhost", index))
            .collect();
        let many_snapshot = RenderSnapshot::capture(&mut many_state, &mut HeavyCache::default());

        let mut args = make_local_args();
        args.hide_storage = true;
        let mut empty_buffer = BufferWriter::new();
        let empty_rows = FrameRenderer::render_local_devices(
            &mut empty_buffer,
            &empty_snapshot,
            &args,
            120,
            40,
            None,
        );
        let mut many_buffer = BufferWriter::new();
        let many_rows = FrameRenderer::render_local_devices(
            &mut many_buffer,
            &many_snapshot,
            &args,
            120,
            40,
            None,
        );

        assert_eq!(empty_rows, many_rows);
        assert_eq!(empty_buffer.get_buffer(), many_buffer.get_buffer());
    }

    #[test]
    fn hidden_remote_storage_keeps_cpu_and_memory_on_host_tabs() {
        let mut state = AppState::new();
        state.is_local_mode = false;
        state.tabs = vec![
            "All".into(),
            crate::ui::tabs::USERS_TAB_NAME.into(),
            crate::ui::tabs::TOPOLOGY_TAB_NAME.into(),
            "host-a".into(),
        ];
        state.current_tab = 3;
        let mut cpu = make_cpu();
        cpu.host_id = "host-a".into();
        cpu.hostname = "host-a".into();
        state.cpu_info = vec![cpu];
        state.memory_info = vec![make_memory("host-a")];
        state.storage_info = vec![make_storage("host-a", 0)];
        let snapshot = RenderSnapshot::capture(&mut state, &mut HeavyCache::default());
        let mut args = ViewArgs::empty();
        args.hosts = Some(vec!["host-a".into()]);
        args.hide_storage = true;

        let mut hidden = BufferWriter::new();
        FrameRenderer::render_remote_devices(&mut hidden, &snapshot, &args, 120, None);
        let hidden = hidden.get_buffer();
        assert!(hidden.contains("CPU  "), "CPU row missing: {hidden}");
        assert!(
            hidden.contains("Host Memory"),
            "memory row missing: {hidden}"
        );
        assert!(!hidden.contains("Disk "), "storage row remained: {hidden}");

        args.hide_storage = false;
        let mut visible = BufferWriter::new();
        FrameRenderer::render_remote_devices(&mut visible, &snapshot, &args, 120, None);
        assert!(visible.get_buffer().contains("Disk "));

        let mut all_state = state;
        all_state.current_tab = 0;
        let all_snapshot = RenderSnapshot::capture(&mut all_state, &mut HeavyCache::default());
        let mut all = BufferWriter::new();
        FrameRenderer::render_remote_devices(&mut all, &all_snapshot, &args, 120, None);
        assert!(all.get_buffer().is_empty(), "All tab emitted devices");
    }

    #[test]
    fn hide_storage_does_not_change_storage_free_tabs_or_help() {
        let mut ssh_args = ViewArgs::empty();
        ssh_args.ssh = Some("user@host-a".into());

        let mut replay_args = ViewArgs::empty();
        replay_args.replay = Some("recording.ndjson".into());

        let mut configured_http_args = ViewArgs::empty();
        configured_http_args.hosts = Some(vec!["host-a:9090".into()]);

        for (transport, args, replay) in [
            ("ssh", ssh_args, false),
            ("replay", replay_args, true),
            ("configured HTTP", configured_http_args, false),
        ] {
            for current_tab in [1, 2] {
                let mut state = AppState::new();
                state.is_local_mode = false;
                state.tabs = vec![
                    "All".into(),
                    crate::ui::tabs::USERS_TAB_NAME.into(),
                    crate::ui::tabs::TOPOLOGY_TAB_NAME.into(),
                    "host-a".into(),
                ];
                state.current_tab = current_tab;
                state.storage_info = vec![make_storage("host-a", 0)];
                if replay {
                    state.replay = Some(crate::view::data_collection::initial_replay_state(
                        1.0, false,
                    ));
                }
                let snapshot = RenderSnapshot::capture(&mut state, &mut HeavyCache::default());

                let mut hidden_args = args.clone();
                hidden_args.hide_storage = true;
                let (visible, _) = FrameRenderer::render_main(&snapshot, &args, 120, 40, None);
                let (hidden, _) =
                    FrameRenderer::render_main(&snapshot, &hidden_args, 120, 40, None);
                let visible_body = visible
                    .split_once("\r\n")
                    .map_or(&*visible, |(_, body)| body);
                let hidden_body = hidden.split_once("\r\n").map_or(&*hidden, |(_, body)| body);
                assert_eq!(
                    visible_body, hidden_body,
                    "{transport} tab {current_tab} changed"
                );

                assert_eq!(
                    FrameRenderer::render_help(&snapshot, &args, 120, 50),
                    FrameRenderer::render_help(&snapshot, &hidden_args, 120, 50),
                    "{transport} help changed"
                );
            }
        }
    }

    #[test]
    fn replay_hide_storage_suppresses_recorded_storage_rows() {
        let mut state = AppState::new();
        state.is_local_mode = false;
        state.storage_info = vec![make_storage("recorded-host", 0)];
        let snapshot = RenderSnapshot::capture(&mut state, &mut HeavyCache::default());
        let mut args = ViewArgs::empty();
        args.replay = Some("recording.ndjson".into());
        args.hide_storage = true;

        let (hidden, _) = FrameRenderer::render_main(&snapshot, &args, 120, 40, None);
        assert!(!hidden.contains("Disk "));
        assert!(!hidden.contains("hidden-mount"));

        args.hide_storage = false;
        let (visible, _) = FrameRenderer::render_main(&snapshot, &args, 120, 40, None);
        assert!(visible.contains("Disk "));
    }

    #[test]
    fn hidden_replay_renders_the_gpu_count_reserved_by_remote_layout() {
        let mut state = AppState::new();
        state.is_local_mode = false;
        state.gpu_info = (0..30)
            .map(|index| make_gpu(&format!("gpu-{index}"), &format!("G{index:02}")))
            .collect();
        state.storage_info = (0..50)
            .map(|index| make_storage("recorded-host", index))
            .collect();
        let snapshot = RenderSnapshot::capture(&mut state, &mut HeavyCache::default());
        let mut args = ViewArgs::empty();
        args.replay = Some("recording.ndjson".into());
        args.hide_storage = true;

        let content_area = LayoutCalculator::calculate_content_area(&snapshot, 120, 40);
        let params =
            LayoutCalculator::calculate_gpu_display_params(&snapshot, &args, &content_area);
        let (content, _) = FrameRenderer::render_main(&snapshot, &args, 120, 40, None);
        let rendered_gpus = (0..30)
            .filter(|index| content.contains(&format!("G{index:02}")))
            .count();

        assert_eq!(rendered_gpus, params.max_items.min(30));
        assert!(!content.contains("Disk "));
        assert!(!content.contains("hidden-mount"));
    }

    // -----------------------------------------------------------------------
    // FrameRenderer: construction
    // -----------------------------------------------------------------------

    #[test]
    fn test_frame_renderer_is_zero_sized() {
        // FrameRenderer is a unit struct; assert it holds no state.
        assert_eq!(std::mem::size_of::<FrameRenderer>(), 0);
    }

    // -----------------------------------------------------------------------
    // render_loading: smoke tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_render_loading_does_not_panic() {
        let snapshot = make_snapshot();
        let output = FrameRenderer::render_loading(&snapshot, false, 80, 24);
        // Loading screen must produce some output even when state is empty.
        assert!(!output.is_empty());
    }

    #[test]
    fn test_render_loading_remote_does_not_panic() {
        let snapshot = make_snapshot();
        let output = FrameRenderer::render_loading(&snapshot, true, 80, 24);
        assert!(!output.is_empty());
    }

    #[test]
    fn test_render_loading_with_startup_status_lines() {
        let mut state = AppState::new();
        state
            .startup_status_lines
            .push("Connecting to GPUs...".to_string());
        let snapshot = RenderSnapshot::capture(&mut state, &mut HeavyCache::default());
        // Should not panic and produce output with the status line.
        let output = FrameRenderer::render_loading(&snapshot, false, 80, 24);
        assert!(!output.is_empty());
    }

    // -----------------------------------------------------------------------
    // render_main: smoke tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_render_main_does_not_panic_empty_state() {
        let snapshot = make_snapshot();
        let args = make_local_args();
        let (output, _) = FrameRenderer::render_main(&snapshot, &args, 80, 24, None);
        // Header must be present.
        assert!(output.contains("all-smi"));
    }

    #[test]
    fn test_render_main_contains_header_timestamp() {
        let snapshot = make_snapshot();
        let args = make_local_args();
        let (output, _) = FrameRenderer::render_main(&snapshot, &args, 120, 40, None);
        // The header includes the current year which is deterministic for the test run.
        assert!(output.contains("all-smi - 20"));
    }

    #[test]
    fn test_render_main_contains_version() {
        let snapshot = make_snapshot();
        let args = make_local_args();
        let (output, _) = FrameRenderer::render_main(&snapshot, &args, 80, 24, None);
        let version = env!("CARGO_PKG_VERSION");
        assert!(output.contains(version));
    }

    // -----------------------------------------------------------------------
    // render_disconnection_notification: box geometry
    // -----------------------------------------------------------------------

    #[test]
    fn test_disconnection_notification_width_too_narrow_produces_no_box() {
        // width=9 → box_width = min(9-4, 60) = 5 which is < 6, so nothing is rendered
        // (only the two leading blank lines appear).
        let mut buffer = BufferWriter::new();
        FrameRenderer::render_disconnection_notification(&mut buffer, "node1", 9, None);
        let output = buffer.get_buffer().to_string();
        // The box should NOT be rendered; the output must not contain the box corner.
        assert!(!output.contains('\u{250c}'));
    }

    #[test]
    fn test_disconnection_notification_normal_width_contains_hostname() {
        let mut buffer = BufferWriter::new();
        FrameRenderer::render_disconnection_notification(&mut buffer, "my-node", 80, None);
        let output = buffer.get_buffer().to_string();
        assert!(output.contains("my-node"));
        assert!(output.contains("CONNECTION LOST"));
    }

    #[test]
    fn test_disconnection_notification_box_max_width_capped_at_60() {
        // With a very wide terminal (200 cols) the box should be capped at 60 chars.
        let mut buffer = BufferWriter::new();
        FrameRenderer::render_disconnection_notification(&mut buffer, "node1", 200, None);
        let output = buffer.get_buffer().to_string();
        // The box top border is: "─" repeated (box_width-2) times, capped at 58 for width=200.
        // Count the number of consecutive box-drawing horizontal lines.
        let horizontal_line_count = output.matches('\u{2500}').count();
        // max box_width = 60, so max horizontal lines per border = 58
        // Two borders (top + bottom) → at most 116.
        assert!(horizontal_line_count <= 116);
        // But there must be at least some lines (it renders).
        assert!(horizontal_line_count > 0);
    }

    #[test]
    fn disconnection_notification_shows_the_cause_for_an_ssh_host() {
        let mut status = ConnectionStatus::new("a@b:22".into(), "ssh://a@b".into());
        status.mark_failure("host-key-rejected: key has\x1b[2J changed".into());
        let render = |status: &ConnectionStatus| {
            let mut buffer = BufferWriter::new();
            FrameRenderer::render_disconnection_notification(
                &mut buffer,
                "a@b:22",
                80,
                Some(status),
            );
            buffer.get_buffer().to_string()
        };
        let output = render(&status);
        assert!(output.contains("host-key-rejected: key has[2J changed"));
        assert!(output.contains("CONNECTION LOST"));

        status.last_error = None;
        status.connection_state = Some("connecting".into());
        let output = render(&status);
        assert!(output.contains("CONNECTING"));
        assert!(output.contains("Waiting for the first result"));
        assert!(!output.contains("CONNECTION LOST"));
        assert!(!output.contains("Unable to retrieve"));
    }

    #[test]
    fn wrap_words_breaks_at_spaces_and_splits_long_words() {
        assert_eq!(wrap_words("ab cd ef", 5, 4), ["ab cd", "ef"]);
        assert_eq!(wrap_words("a bcdefgh i", 3, 9), ["a", "bcd", "efg", "h i"]);
        assert_eq!(wrap_words("a b c d", 1, 2), ["a", "b"]);
        assert!(wrap_words("", 5, 4).is_empty());
    }

    #[test]
    fn tab_of_an_ssh_host_without_devices_says_why() {
        let host = "a@b:22".to_string();
        let mut status = ConnectionStatus::new(host.clone(), "ssh://a@b".into());
        let render = |status: &ConnectionStatus| {
            let mut state = AppState::new();
            state.is_local_mode = false;
            state.loading = false;
            state.tabs = vec!["All".into(), host.clone()];
            state.current_tab = 1;
            state.connection_status.insert(host.clone(), status.clone());
            let snapshot = RenderSnapshot::capture(&mut state, &mut HeavyCache::default());
            let mut args = make_local_args();
            args.ssh = Some("a@b".into());
            FrameRenderer::render_main(&snapshot, &args, 100, 40, None).0
        };
        status.mark_success();
        assert!(!render(&status).contains("NO DEVICE DATA"));
        status.last_error = Some("unsupported: no all-smi, nvidia-smi, or rocm-smi".into());
        let output = render(&status);
        assert!(output.contains("NO DEVICE DATA"), "{output}");
        assert!(output.contains("unsupported: no all-smi, nvidia-smi, or rocm-smi"));
        status.mark_failure("timeout: a version probe did not finish".into());
        let output = render(&status);
        assert!(output.contains("timeout: a version probe did not finish"));
    }

    #[test]
    fn test_disconnection_notification_long_hostname_is_truncated() {
        // A hostname that exceeds inner_width (box_width - 4) should be truncated.
        let long_hostname = "a".repeat(200);
        let mut buffer = BufferWriter::new();
        FrameRenderer::render_disconnection_notification(&mut buffer, &long_hostname, 80, None);
        let output = buffer.get_buffer().to_string();
        // "Node: " prefix plus some of the hostname must appear, but not all 200 'a's.
        assert!(output.contains("Node: "));
        assert!(!output.contains(&long_hostname));
    }

    // -----------------------------------------------------------------------
    // render_help: smoke test
    // -----------------------------------------------------------------------

    #[test]
    fn test_render_help_does_not_panic() {
        let snapshot = make_snapshot();
        let args = make_local_args();
        let output = FrameRenderer::render_help(&snapshot, &args, 80, 24);
        // Help popup must produce output.
        assert!(!output.is_empty());
    }

    // -----------------------------------------------------------------------
    // topology_target_host: remote-mode host selection
    // -----------------------------------------------------------------------

    /// Build a minimal remote-mode snapshot whose tab strip mirrors the
    /// layout produced by `update_remote_tabs`:
    /// `[All, Users, Topology, host1, host2]`. Helpers for the host-
    /// selection tests below.
    fn make_remote_topology_snapshot(last_host: Option<&str>) -> RenderSnapshot {
        let mut state = AppState::new();
        state.is_local_mode = false;
        state.tabs = vec![
            "All".to_string(),
            crate::ui::tabs::USERS_TAB_NAME.to_string(),
            crate::ui::tabs::TOPOLOGY_TAB_NAME.to_string(),
            "host1".to_string(),
            "host2".to_string(),
        ];
        state.topology_last_host_tab = last_host.map(|s| s.to_string());
        RenderSnapshot::capture(&mut state, &mut HeavyCache::default())
    }

    #[test]
    fn topology_target_host_uses_last_host_tab_when_set() {
        // When the operator has previously selected "host2", the Topology
        // tab should render that host — not fall through to the first
        // host-shaped tab ("host1").
        let snapshot = make_remote_topology_snapshot(Some("host2"));
        assert_eq!(topology_target_host(&snapshot), "host2");
    }

    #[test]
    fn topology_target_host_falls_back_to_first_host_when_unset() {
        // With no remembered selection the renderer falls back to the
        // first host-shaped tab after the reserved ones.
        let snapshot = make_remote_topology_snapshot(None);
        assert_eq!(topology_target_host(&snapshot), "host1");
    }

    #[test]
    fn topology_target_host_falls_back_when_remembered_host_missing() {
        // The remembered host "ghost" is not in the tab strip → fall back
        // to the first host tab rather than returning the stale name.
        let snapshot = make_remote_topology_snapshot(Some("ghost"));
        assert_eq!(topology_target_host(&snapshot), "host1");
    }

    // -----------------------------------------------------------------------
    // Degenerate and minimum terminal geometry (issue #326).
    //
    // `ui::viewport::MIN_COLS` claims to sit above every unchecked width
    // subtraction in the renderer set. That claim is only worth anything if
    // it is checked against a snapshot that actually reaches those
    // renderers, so these drive real device rows rather than the empty
    // snapshot the smoke tests above use.
    // -----------------------------------------------------------------------

    #[test]
    fn lookup_vgpu_host_stale_index_falls_back_to_none() {
        // A cached map whose index points past the (shorter) info slice must
        // be treated as not found instead of panicking.
        let mut lookup = HashMap::new();
        lookup.insert("GPU-X".to_string(), 3usize);
        let gpu = make_gpu("GPU-X", "A100");
        assert!(lookup_vgpu_host(&lookup, &[], &gpu).is_none());
    }

    #[test]
    fn lookup_mig_gpu_stale_index_falls_back_to_none() {
        let mut lookup = HashMap::new();
        lookup.insert("GPU-X".to_string(), 3usize);
        let gpu = make_gpu("GPU-X", "A100");
        assert!(lookup_mig_gpu(&lookup, &[], &gpu).is_none());
    }

    fn make_gpu(uuid: &str, name: &str) -> crate::device::GpuInfo {
        crate::device::GpuInfo {
            uuid: uuid.to_string(),
            time: String::new(),
            name: name.to_string(),
            device_type: "GPU".to_string(),
            host_id: "localhost".to_string(),
            hostname: "testhost".to_string(),
            instance: "testhost".to_string(),
            utilization: 42.0,
            ane_utilization: 5.0,
            dla_utilization: None,
            tensorcore_utilization: None,
            temperature: 61,
            used_memory: 8 * 1024 * 1024 * 1024,
            total_memory: 24 * 1024 * 1024 * 1024,
            frequency: 1400,
            power_consumption: 120.0,
            gpu_core_count: Some(38),
            temperature_threshold_slowdown: Some(93),
            temperature_threshold_shutdown: Some(98),
            temperature_threshold_max_operating: Some(87),
            temperature_threshold_acoustic: None,
            performance_state: Some(2),
            fan_speed_rpm: None,
            numa_node_id: None,
            gsp_firmware_mode: None,
            gsp_firmware_version: None,
            nvlink_remote_devices: Vec::new(),
            gpm_metrics: None,
            detail: HashMap::new(),
        }
    }

    fn make_cpu() -> crate::device::CpuInfo {
        use crate::device::{CoreType, CoreUtilization, CpuPlatformType};
        crate::device::CpuInfo {
            host_id: "localhost".to_string(),
            hostname: "testhost".to_string(),
            instance: "testhost".to_string(),
            cpu_model: "Test CPU".to_string(),
            architecture: "aarch64".to_string(),
            platform_type: CpuPlatformType::AppleSilicon,
            socket_count: 1,
            total_cores: 4,
            total_threads: 4,
            base_frequency_mhz: 2400,
            max_frequency_mhz: 3600,
            cache_size_mb: 16,
            utilization: 37.5,
            temperature: Some(55),
            power_consumption: Some(18.0),
            per_core_utilization: (0..4)
                .map(|i| CoreUtilization {
                    core_id: i,
                    core_type: CoreType::Standard,
                    utilization: f64::from(i) * 20.0,
                    tier_index: None,
                })
                .collect(),
            ..crate::device::CpuInfo::test_default()
        }
    }

    /// A local-mode snapshot carrying device rows, so `render_main` walks the
    /// GPU and CPU gauge renderers instead of short-circuiting on empty
    /// vectors. The Apple-named GPU is deliberate: it selects the
    /// three-gauge layout in `gpu_renderer`, which is the narrowest-tolerant
    /// row in the whole renderer set.
    fn make_populated_snapshot() -> RenderSnapshot {
        let mut state = AppState::new();
        state.is_local_mode = true;
        state.gpu_info = vec![
            make_gpu("gpu-0", "Apple M3 Max"),
            make_gpu("gpu-1", "NVIDIA H100 80GB HBM3"),
        ];
        state.cpu_info = vec![make_cpu()];
        RenderSnapshot::capture(&mut state, &mut HeavyCache::default())
    }

    #[test]
    fn render_paths_survive_every_size_at_or_above_the_minimum() {
        use crate::ui::viewport::{MIN_COLS, MIN_ROWS};

        let snapshot = make_populated_snapshot();
        let args = make_local_args();

        // Bounded sweep across the interesting band just above the floor,
        // plus a couple of ordinary sizes. Every width in this range crosses
        // at least one gauge-layout branch.
        for cols in MIN_COLS..=(MIN_COLS + 12) {
            for rows in MIN_ROWS..=(MIN_ROWS + 6) {
                let (main, _) = FrameRenderer::render_main(&snapshot, &args, cols, rows, None);
                assert!(
                    !main.is_empty(),
                    "render_main produced nothing at {cols}x{rows}"
                );
                let _ = FrameRenderer::render_loading(&snapshot, false, cols, rows);
                let _ = FrameRenderer::render_loading(&snapshot, true, cols, rows);
                let _ = FrameRenderer::render_help(&snapshot, &args, cols, rows);
                let _ = FrameRenderer::render_alert_panel(&snapshot, cols, rows);
            }
        }
    }

    #[test]
    fn render_paths_survive_a_resolved_zero_size_pty() {
        use crate::ui::viewport::Viewport;

        // End to end for the reported reproduction: a pty with no window
        // size reports 0x0, `Viewport` resolves it, and the frame composes
        // normally. Before the fix this aborted in `print_function_keys`.
        let viewport = Viewport::resolve(0, 0);
        assert!(viewport.is_renderable());

        let snapshot = make_populated_snapshot();
        let args = make_local_args();
        let (content, _) =
            FrameRenderer::render_main(&snapshot, &args, viewport.cols, viewport.rows, None);
        assert!(content.contains("all-smi"));
        assert!(
            content.contains("h:Help"),
            "the status bar must render on a resolved zero-size pty"
        );
    }

    #[test]
    fn local_frame_assigns_live_values_to_the_summary_only() {
        let snapshot = make_populated_snapshot();
        let args = make_local_args();
        let (content, _) = FrameRenderer::render_main(&snapshot, &args, 120, 40, None);

        // Inventory rows remain, but the former NODE/GPU/CPU/Memory live
        // fields and duplicate gauges do not compete with the summary and
        // Activity panel anymore.
        assert!(
            content.contains("Cores "),
            "hardware details missing: {content}"
        );
        for repeated in [" Util:", " VRAM:", "Host Memory", " Pwr:"] {
            assert!(
                !content.contains(repeated),
                "duplicate local metric {repeated:?} remained: {content}"
            );
        }
    }

    #[test]
    fn tall_help_popup_survives_a_one_column_terminal() {
        use crate::ui::viewport::Viewport;

        // The help popup only reaches its two-column shortcut layout once
        // the terminal is tall enough, so a narrow-and-tall geometry is the
        // one that exercises `help.rs`'s width arithmetic. Production gates
        // this size out, which the assertion records.
        assert!(!Viewport { cols: 1, rows: 40 }.is_renderable());

        let snapshot = make_populated_snapshot();
        let args = make_local_args();
        let resolved = Viewport::resolve(0, 40);
        let _ = FrameRenderer::render_help(&snapshot, &args, resolved.cols, resolved.rows);
    }

    #[test]
    fn current_username_is_resolved_once() {
        // Pointer equality only holds for the cached `&'static str`; a
        // per-call lookup would hand back a fresh allocation each time.
        assert!(std::ptr::eq(current_username(), current_username()));
    }

    /// Issue #576: a host's tab shows that host's status, whatever name
    /// another host reports for itself.
    #[test]
    fn a_reported_hostname_does_not_select_another_tabs_status() {
        let (a, b) = ("host-a:9090", "host-b:9090");
        let mut state = AppState::new();
        state.is_local_mode = false;
        state.loading = false;
        state.tabs = vec!["All".into(), a.into(), b.into()];
        state.current_tab = 2;
        let mut first = ConnectionStatus::new(a.into(), format!("http://{a}"));
        first.mark_success();
        first.actual_hostname = Some(b.into());
        let mut second = ConnectionStatus::new(b.into(), format!("http://{b}"));
        second.mark_failure("HTTP 500 Internal Server Error".into());
        state.hostname_to_host_id.insert(b.into(), a.into());
        state.connection_status.insert(a.into(), first);
        state.connection_status.insert(b.into(), second);
        let snapshot = RenderSnapshot::capture(&mut state, &mut HeavyCache::default());
        let mut args = make_local_args();
        args.hosts = Some(vec![a.into(), b.into()]);

        let (output, _) = FrameRenderer::render_main(&snapshot, &args, 100, 40, None);
        assert!(output.contains("CONNECTION LOST"), "{output}");
        assert!(
            output.contains("HTTP 500 Internal Server Error"),
            "{output}"
        );
    }
}
