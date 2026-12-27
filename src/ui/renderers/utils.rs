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

//! Shared rendering utilities used across multiple renderer modules.

use crate::ui::text::{display_width, truncate_to_width};

/// Indentation applied to per-instance rows nested under a GPU line (vGPU
/// instances, MIG instances, and the thermal/P-state / hardware-details
/// secondary rows in the GPU renderer).
///
/// Six spaces were chosen because two of the three affected renderers
/// (vGPU and MIG) already used that width, and it provides a visually
/// clear nesting depth beneath the parent GPU row.
pub(crate) const SUB_ITEM_INDENT: &str = "      ";

/// Indentation applied to section-header lines (e.g. "vGPU host:" and
/// "MIG host:") that introduce a nested block beneath a parent GPU row.
///
/// Two spaces keep the header tight to the left edge while still
/// signalling that it belongs to the GPU row above it.
pub(crate) const SECTION_HEADER_INDENT: &str = "  ";

/// Cells of a host name field. Longer names scroll.
pub(crate) const HOSTNAME_WIDTH: usize = 9;

/// Cells of a GPU or CPU name field. Longer names scroll.
pub(crate) const DEVICE_NAME_WIDTH: usize = 15;

/// Truncate a display string to at most `max_cells` terminal cells, including
/// the ellipsis (`…`, U+2026, one cell) that is appended when something was cut.
///
/// CJK characters and most emoji take two cells, so the result can be one cell
/// short of the cap. Pad it with [`pad_to_width`] rather than `{:<N}`, which
/// counts characters.
///
/// # Examples
///
/// ```ignore
/// assert_eq!(truncate_str("hello", 10), "hello");
/// assert_eq!(truncate_str("hello", 5), "hello");
/// assert_eq!(truncate_str("hello world", 5), "hell…");
/// ```
///
/// [`pad_to_width`]: crate::ui::text::pad_to_width
pub(crate) fn truncate_str(s: &str, max_cells: usize) -> String {
    if display_width(s) <= max_cells {
        return s.to_string();
    }
    let mut out = truncate_to_width(s, max_cells.saturating_sub(1)).into_owned();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_string_stays_empty() {
        assert_eq!(truncate_str("", 0), "");
        assert_eq!(truncate_str("", 5), "");
    }

    #[test]
    fn string_shorter_than_cap_is_unchanged() {
        assert_eq!(truncate_str("abc", 10), "abc");
        assert_eq!(truncate_str("abc", 4), "abc");
    }

    #[test]
    fn string_equal_to_cap_is_unchanged() {
        assert_eq!(truncate_str("abcde", 5), "abcde");
        assert_eq!(truncate_str("abcdefghij", 10), "abcdefghij");
    }

    #[test]
    fn string_longer_than_cap_is_truncated_with_ellipsis() {
        let out = truncate_str("abcdefghij", 5);
        // Total char count must equal max_chars.
        assert_eq!(out.chars().count(), 5);
        // Last character must be the ellipsis.
        assert!(out.ends_with('…'), "expected ellipsis, got: {out:?}");
        // Prefix must be first (max_chars - 1) chars of the original.
        assert!(out.starts_with("abcd"), "unexpected prefix: {out:?}");
    }

    #[test]
    fn truncation_at_cap_one_keeps_only_ellipsis() {
        let out = truncate_str("hello", 1);
        assert_eq!(out, "…");
    }

    #[test]
    fn cjk_characters_count_as_two_cells() {
        let input = "你好世界ABC"; // 4 CJK + 3 ASCII = 11 cells, 15 bytes
        assert_eq!(display_width(input), 11);

        // No truncation: 11 cells fit in cap 11.
        assert_eq!(truncate_str(input, 11), input);
        assert_eq!(truncate_str(input, 15), input);

        // The ellipsis is part of the cap.
        assert_eq!(truncate_str(input, 10), "你好世界A…");
        assert_eq!(truncate_str(input, 5), "你好…");
        // A second character would end at cell 5, so one cell stays unused.
        assert_eq!(truncate_str(input, 4), "你…");
    }

    #[test]
    fn emoji_count_as_two_cells() {
        let input = "🦀🎉🚀AB"; // 3 emoji + 2 ASCII = 8 cells
        assert_eq!(display_width(input), 8);

        assert_eq!(truncate_str(input, 8), input);
        assert_eq!(truncate_str(input, 7), "🦀🎉🚀…");
        assert_eq!(truncate_str(input, 4), "🦀…");
    }

    #[test]
    fn max_chars_zero_returns_empty() {
        // saturating_sub(1) on 0 yields 0, so take(0) collects nothing,
        // then we push '…'. Result: a single ellipsis if max_chars==0
        // only when the string has content; an empty string stays empty.
        assert_eq!(truncate_str("", 0), "");
        // A non-empty string with max_chars=0: "…"
        let out = truncate_str("x", 0);
        // chars().count() == 1 > 0, so we enter the truncation path.
        // take(0.saturating_sub(1) = 0) → empty, then push '…'.
        assert_eq!(out, "…");
    }
}
