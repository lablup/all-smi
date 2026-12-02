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

//! The per-PE utilization row beneath a Furiosa NPU (issue #536).
//!
//! The card utilization on the gauge row is the PE average, which hides a
//! saturated subset of PEs; this row shows each PE. It is truncated, never
//! wrapped: the layout reserves exactly one line for it through
//! [`gpu_has_pe_utilization_row`], and the line count takes no width.

use std::io::Write;

use crossterm::{queue, style::Color, style::Print};

use crate::device::GpuInfo;
use crate::device::readers::detail_keys;
use crate::ui::renderers::utils::SUB_ITEM_INDENT;
use crate::ui::text::print_colored_text;

const LABEL: &str = "PE";
const SEPARATOR: &str = "  ";

/// The same device test as `FuriosaExporter::can_handle`.
fn is_furiosa(gpu: &GpuInfo) -> bool {
    gpu.name.contains("Furiosa") || gpu.name.contains("RNGD") || gpu.name.contains("Warboy")
}

/// Return true when a Furiosa device carries at least one valid per-PE
/// reading. Shared by [`render_pe_utilization_row`] and the layout
/// calculator so the reserved line count and what is drawn never drift.
pub(super) fn gpu_has_pe_utilization_row(gpu: &GpuInfo) -> bool {
    is_furiosa(gpu) && !detail_keys::pe_utilizations(&gpu.detail).is_empty()
}

/// The ` +N more` marker for `dropped` PEs.
fn more_marker(dropped: usize) -> String {
    format!(" +{dropped} more")
}

/// How many of `entries` fit on a `width`-column row after the indent and
/// label, keeping room for the ` +N more` marker whenever some are dropped.
/// Entries are kept or dropped whole.
fn fitting_entries(entries: &[String], width: usize) -> usize {
    let base = SUB_ITEM_INDENT.len() + LABEL.len();
    let mut used = base;
    let widths: Vec<usize> = entries.iter().map(|e| SEPARATOR.len() + e.len()).collect();
    if base + widths.iter().sum::<usize>() <= width {
        return entries.len();
    }
    let mut shown = 0;
    for (k, entry_width) in widths.iter().enumerate() {
        let next = used + entry_width;
        if next + more_marker(entries.len() - (k + 1)).len() > width {
            break;
        }
        used = next;
        shown = k + 1;
    }
    shown
}

/// Render the per-PE row: indent, `PE`, then `<core>:<pct>%` entries in core
/// order. Always exactly one line when [`gpu_has_pe_utilization_row`] holds,
/// whatever `width` is; nothing otherwise.
pub(super) fn render_pe_utilization_row<W: Write>(stdout: &mut W, info: &GpuInfo, width: usize) {
    if !gpu_has_pe_utilization_row(info) {
        return;
    }
    let pes = detail_keys::pe_utilizations(&info.detail);
    let entries: Vec<String> = pes
        .iter()
        .map(|(core, pct)| format!("{core}:{pct:.1}%"))
        .collect();
    let shown = fitting_entries(&entries, width);

    print_colored_text(stdout, SUB_ITEM_INDENT, Color::White, None, None);
    print_colored_text(stdout, LABEL, Color::Cyan, None, None);
    for (core, pct) in pes.iter().take(shown) {
        print_colored_text(stdout, SEPARATOR, Color::White, None, None);
        print_colored_text(stdout, &format!("{core}:"), Color::DarkCyan, None, None);
        print_colored_text(stdout, &format!("{pct:.1}%"), Color::White, None, None);
    }
    let dropped = entries.len() - shown;
    if dropped > 0 {
        print_colored_text(stdout, &more_marker(dropped), Color::DarkGrey, None, None);
    }
    queue!(stdout, Print("\r\n")).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("{i}:25.6%")).collect()
    }

    #[test]
    fn all_entries_fit_without_a_marker() {
        // 6 indent + 2 label + 8 * 9 = 80 columns.
        assert_eq!(fitting_entries(&entries(8), 80), 8);
    }

    #[test]
    fn a_dropped_tail_leaves_room_for_the_marker() {
        // At 79 columns all 8 do not fit; 7 entries (71) plus " +1 more"
        // (8) is 79.
        assert_eq!(fitting_entries(&entries(8), 79), 7);
        // At 40 columns: 8 + 2 * 9 + 8 = 34 fits, 3 entries would be 43.
        assert_eq!(fitting_entries(&entries(8), 40), 2);
    }

    #[test]
    fn a_row_too_narrow_for_any_entry_shows_none() {
        assert_eq!(fitting_entries(&entries(8), 10), 0);
        assert_eq!(fitting_entries(&entries(8), 0), 0);
    }
}
