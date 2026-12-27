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

use crossterm::{
    queue,
    style::{Color, Print},
};
use std::collections::HashMap;
use std::io::Write;

use crate::app_state::ConnectionStatus;
use crate::ui::text::print_colored_text;
use crate::ui::view_state::ViewState;

/// Reserved tab name for the cluster-wide Users tab (issue #189).
///
/// Stored in `AppState::tabs` as a literal string so the existing
/// `Vec<String>` representation keeps working without a breaking
/// enum-based rewrite; the renderer treats this name specially and
/// skips the GPU / storage sections when it is active.
pub const USERS_TAB_NAME: &str = "Users";

/// Reserved tab name for the per-host Topology tab (issue #190).
///
/// Like [`USERS_TAB_NAME`] this is stored as a literal string in
/// `AppState::tabs` so the renderer can special-case it without
/// touching the `Vec<String>` shape.  The Topology tab renders a single
/// host's NvLink / NUMA / PCIe topology; the event handler's `T`
/// binding jumps to this tab.
pub const TOPOLOGY_TAB_NAME: &str = "Topology";

/// Return the index of the Users tab inside `tabs`, or `None` when the
/// tab has not been inserted yet (local mode, replay streams that do
/// not carry process rows).
#[inline]
pub fn users_tab_index(tabs: &[String]) -> Option<usize> {
    tabs.iter().position(|t| t == USERS_TAB_NAME)
}

/// True when `state.current_tab()` is the Users tab.
#[inline]
pub fn is_users_tab_active(state: &dyn ViewState) -> bool {
    users_tab_index(state.tabs()).is_some_and(|i| i == state.current_tab())
}

/// Return the index of the Topology tab inside `tabs`, or `None` when
/// the tab has not been inserted yet.
#[inline]
pub fn topology_tab_index(tabs: &[String]) -> Option<usize> {
    tabs.iter().position(|t| t == TOPOLOGY_TAB_NAME)
}

/// True when `state.current_tab()` is the Topology tab.
#[inline]
pub fn is_topology_tab_active(state: &dyn ViewState) -> bool {
    topology_tab_index(state.tabs()).is_some_and(|i| i == state.current_tab())
}

/// True when `name` is a reserved cluster-level tab ("All", Users,
/// Topology) rather than a per-host tab. Used by callers that want to
/// count or iterate only the host tabs without hard-coding the reserved
/// names at the call site (see issue raised when 50 hosts displayed as
/// `50/52` because the dashboard counted reserved tabs as nodes).
#[inline]
pub fn is_reserved_tab(name: &str) -> bool {
    matches!(name, "All" | USERS_TAB_NAME | TOPOLOGY_TAB_NAME)
}

/// Count host tabs in `tabs`, excluding the reserved cluster-level tabs
/// ("All", Users, Topology). The dashboard's `live/total nodes` figure
/// uses this so newly added cluster-level tabs cannot inflate the
/// denominator again.
#[inline]
pub fn host_tab_count(tabs: &[String]) -> usize {
    tabs.iter().filter(|t| !is_reserved_tab(t)).count()
}

/// Whether a device row belongs on the tab of host `tab`.
///
/// `hostname` is what the host reports for itself, so it counts only for a
/// row without a `host_id`, which a recording can contain. Otherwise one host
/// could put its rows on another host's tab (#576).
pub(crate) fn row_is_on_host_tab(tab: &str, host_id: &str, hostname: &str) -> bool {
    host_id == tab || (host_id.is_empty() && hostname == tab)
}

/// Label of `tab` in the tab strip.
fn tab_label(tab: &str, status: Option<&ConnectionStatus>) -> String {
    let Some(status) = status.filter(|_| tab != "All") else {
        return tab.to_string();
    };
    // SSH mode tabs carry the `user@host:port` host id. Issue #194.
    if !tab.contains('@') || tab.starts_with("http") {
        return status.actual_hostname.as_deref().unwrap_or(tab).to_string();
    }
    // Append the transport chip of a connected host, so the operator can see
    // which command is feeding each tab at a glance, or else the state
    // (`connecting`, `auth-failed`, `backing-off`, ...).
    let base = format_ssh_tab_label(tab);
    let chip = if status.is_connected {
        &status.transport_chip
    } else {
        &status.connection_state
    };
    match chip.as_deref() {
        Some(chip) if !chip.is_empty() => format!("{base}·{chip}"),
        _ => base,
    }
}

/// Columns that a tab with `label` takes, with a space on each side.
fn tab_width(label: &str) -> u16 {
    u16::try_from(label.chars().count() + 2).unwrap_or(u16::MAX)
}

/// The smallest scroll offset, not below `offset`, at which the selected tab
/// fits into a strip of `cols` columns. Offsets count the tabs after "All".
pub fn scroll_offset_for_selected(
    tabs: &[String],
    statuses: &HashMap<String, ConnectionStatus>,
    current_tab: usize,
    offset: usize,
    cols: u16,
) -> usize {
    let Some(selected) = current_tab.checked_sub(1) else {
        return offset;
    };
    let all_width = tabs.first().map_or(0, |all| tab_width(all));
    let mut available = cols.saturating_sub(8).saturating_sub(all_width);
    // Walk back from the selected tab for as long as the tabs still fit.
    let mut smallest = selected;
    for (index, tab) in tabs.iter().skip(1).enumerate().take(current_tab).rev() {
        let width = tab_width(&tab_label(tab, statuses.get(tab)));
        if width > available {
            break;
        }
        available -= width;
        smallest = index;
        if index <= offset {
            break;
        }
    }
    offset.max(smallest)
}

pub fn draw_tabs<W: Write>(stdout: &mut W, state: &dyn ViewState, cols: u16) {
    // Print tabs
    let mut labels: Vec<(String, Color)> = Vec::new();

    // Calculate available width for tabs
    // Reserve space for "Tabs: " prefix (6 chars) plus some padding
    let mut available_width = cols.saturating_sub(8);

    // Always show "All" tab first (index 0)
    if !state.tabs().is_empty() {
        let all_tab = &state.tabs()[0];
        let tab_width = tab_width(all_tab);

        if available_width >= tab_width {
            if state.current_tab() == 0 {
                labels.push((format!(" {all_tab} "), Color::Black));
            } else {
                labels.push((format!(" {all_tab} "), Color::White));
            }
            available_width -= tab_width;
        }
    }

    // Show node tabs starting from scroll offset (skip "All" tab at index 0).
    // SSH labels change width between key presses, so the stored offset may
    // no longer show the selected tab.
    let scroll_offset = scroll_offset_for_selected(
        state.tabs(),
        state.connection_status(),
        state.current_tab(),
        state.tab_scroll_offset(),
        cols,
    );
    let node_tabs: Vec<_> = state
        .tabs()
        .iter()
        .enumerate()
        .skip(1) // Skip "All" tab
        .skip(scroll_offset)
        .collect();

    for (i, tab) in node_tabs {
        let display_name = tab_label(tab, state.connection_status().get(tab));

        let tab_width = tab_width(&display_name);
        if available_width < tab_width {
            break; // No more space
        }

        // Determine color based on connection status and selection
        let color = if state.current_tab() == i {
            Color::Black // Selected tab (will get blue background)
        } else {
            // Check if this tab represents a disconnected node
            let is_connected = if tab != "All" {
                state
                    .connection_status()
                    .get(tab)
                    .map(|status| status.is_connected)
                    .unwrap_or(true) // Default to connected for local mode
            } else {
                true // "All" tab is always "connected"
            };

            if is_connected {
                Color::White // Connected: normal white text
            } else {
                Color::DarkGrey // Disconnected: dimmed grey text
            }
        };

        labels.push((format!(" {display_name} "), color));

        available_width -= tab_width;
    }

    // Render tabs
    render_tab_labels(stdout, labels);
    render_tab_separator(stdout, cols);
}

fn render_tab_labels<W: Write>(stdout: &mut W, labels: Vec<(String, Color)>) {
    queue!(stdout, Print("Tabs: ")).unwrap();
    for (text, color) in labels {
        if color == Color::Black {
            // Selected tab: white text on blue background for good visibility
            print_colored_text(stdout, &text, Color::White, Some(Color::Blue), None);
        } else {
            print_colored_text(stdout, &text, color, None, None);
        }
    }
    queue!(stdout, Print("\r\n")).unwrap();
}

fn render_tab_separator<W: Write>(stdout: &mut W, cols: u16) {
    // Print separator
    let separator = "─".repeat(cols as usize);
    print_colored_text(stdout, &separator, Color::DarkGrey, None, None);
    queue!(stdout, Print("\r\n")).unwrap();
}

/// Format an SSH host-id (`user@host:port`) as a compact tab label.
///
/// Strips the `:22` suffix because SSH's default port is rarely
/// interesting visually; everything else is preserved. Always prefixed
/// with `ssh://` so the transport is obvious in the tab strip.
pub fn format_ssh_tab_label(host_id: &str) -> String {
    let without_default_port = host_id.strip_suffix(":22").unwrap_or(host_id);
    format!("ssh://{without_default_port}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_tab_label_strips_default_port() {
        assert_eq!(
            format_ssh_tab_label("admin@dgx-01:22"),
            "ssh://admin@dgx-01"
        );
    }

    #[test]
    fn ssh_tab_label_preserves_custom_port() {
        assert_eq!(
            format_ssh_tab_label("admin@dgx-01:2222"),
            "ssh://admin@dgx-01:2222"
        );
    }

    #[test]
    fn ssh_tab_shows_the_transport_or_the_failure_state() {
        let host = "admin@dgx-01:22".to_string();
        let mut status = crate::app_state::ConnectionStatus::new(host.clone(), String::new());
        status.transport_chip = Some("native".to_string());
        status.mark_success();
        let mut state = crate::app_state::AppState::new();
        state.is_local_mode = false;
        state.tabs = vec!["All".to_string(), host.clone()];
        let mut render = |status: &crate::app_state::ConnectionStatus| {
            state.connection_status.insert(host.clone(), status.clone());
            let mut out = Vec::new();
            draw_tabs(&mut out, &state, 200);
            String::from_utf8(out).unwrap()
        };
        assert!(render(&status).contains("ssh://admin@dgx-01·native"));
        status.mark_failure("auth-failed: no".to_string());
        assert!(render(&status).contains("ssh://admin@dgx-01·auth-failed"));
    }

    #[test]
    fn host_tab_count_excludes_reserved_tabs() {
        // Mirrors the real remote-mode layout from
        // `remote_collector.rs`: [All, Users, Topology, host1, host2, ...]
        // 50 hosts must register as 50, not 52 (issue: `50/52`).
        let mut tabs = vec![
            "All".to_string(),
            USERS_TAB_NAME.to_string(),
            TOPOLOGY_TAB_NAME.to_string(),
        ];
        for i in 0..50 {
            tabs.push(format!("host-{i}"));
        }
        assert_eq!(host_tab_count(&tabs), 50);

        // Local mode style: only "All" — zero hosts.
        assert_eq!(host_tab_count(&["All".to_string()]), 0);

        // Defensive: empty tab list returns 0.
        assert_eq!(host_tab_count(&[]), 0);
    }

    #[test]
    fn is_reserved_tab_matches_cluster_level_tabs() {
        assert!(is_reserved_tab("All"));
        assert!(is_reserved_tab(USERS_TAB_NAME));
        assert!(is_reserved_tab(TOPOLOGY_TAB_NAME));
        assert!(!is_reserved_tab("dgx-01"));
        assert!(!is_reserved_tab("admin@dgx-01:22"));
    }

    fn ssh_fleet(count: usize, connection_state: &str) -> crate::app_state::AppState {
        let mut state = crate::app_state::AppState::new();
        state.is_local_mode = false;
        state.tabs = vec!["All".to_string()];
        for i in 0..count {
            let host = format!("admin@dgx-{i:02}:22");
            let mut status = ConnectionStatus::new(host.clone(), String::new());
            status.connection_state = Some(connection_state.to_string());
            state.connection_status.insert(host.clone(), status);
            state.tabs.push(host);
        }
        state
    }

    fn strip(state: &crate::app_state::AppState, cols: u16) -> String {
        let mut out = Vec::new();
        draw_tabs(&mut out, state, cols);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn selected_ssh_tab_is_always_drawn() {
        for connection_state in ["connecting", "host-key-rejected"] {
            let mut state = ssh_fleet(12, connection_state);
            for selected in 0..state.tabs.len() {
                state.current_tab = selected;
                // The stored offset is stale, as after a label grew.
                let out = strip(&state, 80);
                let label = match selected {
                    0 => "All".to_string(),
                    i => format!("dgx-{:02}·{connection_state}", i - 1),
                };
                assert!(out.contains(&label), "{selected}: {out}");
            }
        }
    }

    #[test]
    fn scroll_offset_moves_only_as_far_as_needed() {
        let state = ssh_fleet(12, "connecting");
        let offset = |current, offset, cols| {
            scroll_offset_for_selected(&state.tabs, &state.connection_status, current, offset, cols)
        };
        // "ssh://admin@dgx-00·connecting" and two spaces: 31 columns, plus 13
        // for the prefix and "All". The separator counts as one.
        assert_eq!(offset(2, 0, 13 + 62), 0);
        assert_eq!(offset(2, 0, 13 + 61), 1);
        assert_eq!(offset(12, 0, 13 + 62), 10);
        assert_eq!(offset(5, 4, 200), 4);
        assert_eq!(offset(0, 4, 80), 4);
        // Too narrow for any tab: start at the selected one.
        assert_eq!(offset(3, 0, 20), 2);
    }

    #[test]
    fn a_reported_hostname_does_not_place_a_row_on_another_tab() {
        assert!(row_is_on_host_tab("b:9090", "b:9090", "node-b"));
        assert!(!row_is_on_host_tab("b:9090", "a:9090", "b:9090"));
        assert!(row_is_on_host_tab("node-b", "", "node-b"));
    }
}
