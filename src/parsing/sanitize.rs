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

//! Sanitizers for strings that did not originate in all-smi.
//!
//! The TUI writes strings to the terminal as they are, and the differential
//! renderer passes escape sequences through because the renderers' own colour
//! codes have to survive. A control character in a process command line, a
//! remote device name, or a recorded frame would therefore reach the terminal.
//! Call these functions once, where such data enters all-smi, so that
//! everything downstream can print it without further checks.
//!
//! This module builds without the `cli` feature.

use std::borrow::Cow;
use std::collections::HashMap;

use crate::device::{ChassisInfo, CpuInfo, CpuPlatformType, GpuInfo, MemoryInfo, ProcessInfo};
use crate::storage::info::StorageInfo;

/// Longest text field kept, in bytes. Same value as the label-value cap in
/// [`super::common::sanitize_label_value`].
pub const MAX_TEXT_BYTES: usize = 1024;

/// Longest process command line kept, in bytes.
pub const MAX_COMMAND_BYTES: usize = 4096;

/// Longest key kept in a `detail` map, in bytes. Same value as the metric
/// name cap of the Prometheus scrape path.
pub const MAX_DETAIL_KEY_BYTES: usize = 256;

/// Most entries kept in one `detail` map.
pub const MAX_DETAIL_ENTRIES: usize = 256;

/// Most devices of one type accepted from a single host.
#[cfg_attr(not(feature = "cli"), allow(dead_code))]
pub(crate) const MAX_DEVICES_PER_TYPE: usize = 256;

/// Cap process rows to keep pathological input from turning into an OOM:
/// 50 k rows is two orders of magnitude beyond any realistic node (the
/// issue #189 target is 100 nodes x 50 procs = 5 k).
#[cfg_attr(not(feature = "cli"), allow(dead_code))]
pub(crate) const MAX_PROCESS_ROWS: usize = 50_000;

/// Most NVLink entries kept per GPU. Current NVIDIA hardware caps at 18
/// physical links; 32 leaves headroom for future generations.
pub(crate) const MAX_NVLINK_PER_GPU: u32 = 32;

/// Most cores kept per CPU row. No real system exposes more than a few hundred
/// cores; 1024 provides generous headroom while bounding hostile input.
pub(crate) const MAX_CPU_CORES: usize = 1024;

/// Most tiers kept per CPU row. The canonical vocabulary has few entries; 64
/// is far beyond any real machine and safely inside `u8`, so a resolved
/// `tier_index` can never overflow.
pub(crate) const MAX_CPU_TIERS: usize = 64;

/// Most fans, and most power supplies, kept per chassis row.
pub(crate) const MAX_FANS_PER_CHASSIS: usize = 256;

/// Whether `c` can change how a terminal displays the text around it.
///
/// Covers C0, DEL, and C1 (`char::is_control`), the bidirectional controls,
/// line and paragraph separators, and the invisible format characters that
/// carry no meaning of their own, tag characters included. ZWJ and ZWNJ are
/// allowed because several scripts and emoji sequences need them.
pub fn is_terminal_unsafe(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061C}'
                | '\u{200B}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{206F}'
                | '\u{FEFF}'
                | '\u{FFF9}'..='\u{FFFB}'
                | '\u{E0000}'..='\u{E007F}'
        )
}

/// Make `s` safe to print on one terminal line and at most `max_bytes` long.
///
/// Tab, LF, and CR each become one space so the words around them stay apart.
/// Every other [`is_terminal_unsafe`] character is removed. The result is cut
/// at a char boundary. Input whose kept part is clean is returned borrowed.
///
/// At most four times `max_bytes` of `s` are read, so a huge string costs no
/// more than a long one even when nearly all of it has to be removed.
pub fn sanitize_text(s: &str, max_bytes: usize) -> Cow<'_, str> {
    let kept = prefix_within(s, max_bytes);
    if !kept.chars().any(is_terminal_unsafe) {
        return Cow::Borrowed(kept);
    }

    let mut out = String::with_capacity(kept.len());
    for c in prefix_within(s, max_bytes.saturating_mul(4)).chars() {
        let c = match c {
            '\t' | '\n' | '\r' => ' ',
            c if is_terminal_unsafe(c) => continue,
            c => c,
        };
        if out.len() + c.len_utf8() > max_bytes {
            break;
        }
        out.push(c);
    }
    Cow::Owned(out)
}

/// In-place form of [`sanitize_text`]. Does not allocate for clean input, and
/// gives the memory of a cut-off tail back.
pub fn sanitize_text_in_place(s: &mut String, max_bytes: usize) {
    let kept = match sanitize_text(s, max_bytes) {
        Cow::Borrowed(clean) => Ok(clean.len()),
        Cow::Owned(cleaned) => Err(cleaned),
    };
    match kept {
        Ok(len) if len < s.len() => {
            s.truncate(len);
            s.shrink_to_fit();
        }
        Ok(_) => {}
        Err(cleaned) => *s = cleaned,
    }
}

/// Longest prefix of `s` that fits in `max_bytes` and ends on a char boundary.
fn prefix_within(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn text(s: &mut String) {
    sanitize_text_in_place(s, MAX_TEXT_BYTES);
}

/// Sanitize the keys and values of a `detail` map and bound its size.
///
/// The map is rebuilt only when a key changes or there are too many entries.
/// The rebuild visits unchanged keys first and in sorted order, so the result
/// does not depend on hash order and a cleaned-up key never replaces an entry
/// that already had that name.
fn sanitize_detail(detail: &mut HashMap<String, String>) {
    let key_changes =
        |key: &str| key.len() > MAX_DETAIL_KEY_BYTES || key.chars().any(is_terminal_unsafe);

    if detail.len() > MAX_DETAIL_ENTRIES || detail.keys().any(|key| key_changes(key)) {
        // Taking the map drops its table, which may have been grown for far
        // more entries than are kept.
        let mut entries: Vec<(bool, String, String)> = std::mem::take(detail)
            .into_iter()
            .map(|(key, value)| (key_changes(&key), key, value))
            .collect();
        entries.sort_unstable();
        for (_, mut key, value) in entries {
            if detail.len() >= MAX_DETAIL_ENTRIES {
                break;
            }
            sanitize_text_in_place(&mut key, MAX_DETAIL_KEY_BYTES);
            detail.entry(key).or_insert(value);
        }
    }

    detail.values_mut().for_each(text);
}

// A `String` field added to one of these types has to be added here too. The
// leaf-by-leaf test in `src/snapshot/sanitize_tests.rs` fails until it is.

/// Sanitize every string in a GPU row.
pub fn sanitize_gpu(g: &mut GpuInfo) {
    for s in [
        &mut g.uuid,
        &mut g.time,
        &mut g.name,
        &mut g.device_type,
        &mut g.host_id,
        &mut g.hostname,
        &mut g.instance,
    ] {
        text(s);
    }
    if let Some(version) = &mut g.gsp_firmware_version {
        text(version);
    }
    truncate_rows(&mut g.nvlink_remote_devices, MAX_NVLINK_PER_GPU as usize);
    if let Some(gpm) = &mut g.gpm_metrics {
        // Same range as the scrape path. A large JSON number becomes an
        // infinite `f32`.
        for ratio in [&mut gpm.sm_occupancy, &mut gpm.memory_bandwidth_utilization] {
            *ratio = ratio.filter(|v| (0.0..=1.0).contains(v));
        }
    }
    sanitize_detail(&mut g.detail);
}

/// Sanitize every string in a CPU row.
pub fn sanitize_cpu(c: &mut CpuInfo) {
    for s in [
        &mut c.host_id,
        &mut c.hostname,
        &mut c.instance,
        &mut c.cpu_model,
        &mut c.architecture,
        &mut c.time,
    ] {
        text(s);
    }
    if let CpuPlatformType::Other(name) = &mut c.platform_type {
        text(name);
    }
    truncate_rows(&mut c.per_socket_info, MAX_CPU_CORES);
    truncate_rows(&mut c.per_core_utilization, MAX_CPU_CORES);
    truncate_rows(&mut c.cpu_tiers, MAX_CPU_TIERS);
    for tier in &mut c.cpu_tiers {
        text(&mut tier.label);
    }
}

/// Sanitize every string in a memory row.
pub fn sanitize_memory(m: &mut MemoryInfo) {
    for s in [
        &mut m.host_id,
        &mut m.hostname,
        &mut m.instance,
        &mut m.time,
    ] {
        text(s);
    }
}

/// Sanitize every string in a chassis row.
pub fn sanitize_chassis(c: &mut ChassisInfo) {
    for s in [
        &mut c.host_id,
        &mut c.hostname,
        &mut c.instance,
        &mut c.time,
    ] {
        text(s);
    }
    if let Some(pressure) = &mut c.thermal_pressure {
        text(pressure);
    }
    truncate_rows(&mut c.fan_speeds, MAX_FANS_PER_CHASSIS);
    truncate_rows(&mut c.psu_status, MAX_FANS_PER_CHASSIS);
    for fan in &mut c.fan_speeds {
        text(&mut fan.name);
    }
    for psu in &mut c.psu_status {
        text(&mut psu.name);
    }
    sanitize_detail(&mut c.detail);
}

/// Sanitize every string in a process row.
pub fn sanitize_process(p: &mut ProcessInfo) {
    for s in [
        &mut p.device_uuid,
        &mut p.process_name,
        &mut p.user,
        &mut p.state,
        &mut p.start_time,
    ] {
        text(s);
    }
    sanitize_text_in_place(&mut p.command, MAX_COMMAND_BYTES);
}

/// Sanitize every string in a storage row.
pub fn sanitize_storage(s: &mut StorageInfo) {
    for field in [&mut s.mount_point, &mut s.host_id, &mut s.hostname] {
        text(field);
    }
}

/// Truncate to `max_rows`, then sanitize each remaining row.
pub fn sanitize_rows<T>(rows: &mut Vec<T>, max_rows: usize, f: impl Fn(&mut T)) {
    truncate_rows(rows, max_rows);
    rows.iter_mut().for_each(f);
}

/// `Vec::truncate` that also gives the memory of the dropped rows back.
fn truncate_rows<T>(rows: &mut Vec<T>, max_rows: usize) {
    if rows.len() > max_rows {
        rows.truncate(max_rows);
        rows.shrink_to_fit();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_every_unsafe_class() {
        for c in [
            '\0',
            '\u{7}',
            '\u{1b}',
            '\u{7f}',
            '\u{80}',
            '\u{85}',
            '\u{9b}',
            '\u{9f}',
            '\u{61c}',
            '\u{200b}',
            '\u{200e}',
            '\u{200f}',
            '\u{2028}',
            '\u{2029}',
            '\u{202a}',
            '\u{202e}',
            '\u{2060}',
            '\u{2064}',
            '\u{2066}',
            '\u{2069}',
            '\u{206f}',
            '\u{feff}',
            '\u{fff9}',
            '\u{fffb}',
            '\u{e0001}',
            '\u{e007f}',
        ] {
            assert!(is_terminal_unsafe(c), "{c:?}");
            assert_eq!(sanitize_text(&format!("a{c}b"), 16), "ab", "{c:?}");
        }
    }

    #[test]
    fn label_values_lose_the_same_characters() {
        use crate::parsing::common::{sanitize_label_value, strip_control_chars};
        assert_eq!(strip_control_chars("a\u{202e}b\u{200b}c\td"), "abcd");
        assert_eq!(sanitize_label_value("\"a\u{2066}b\""), "ab");
    }

    #[test]
    fn line_and_tab_controls_become_one_space_each() {
        assert_eq!(sanitize_text("a\tb\nc\rd", 16), "a b c d");
    }

    #[test]
    fn keeps_joiners_and_ordinary_unicode_borrowed() {
        for s in ["", "plain text", "서버-1", "a\u{200c}b", "👩\u{200d}💻"] {
            assert!(
                matches!(sanitize_text(s, 64), Cow::Borrowed(b) if b == s),
                "{s:?}"
            );
        }
    }

    #[test]
    fn truncates_on_a_char_boundary() {
        // '가' is three bytes, so a 4-byte cap falls inside the second one.
        assert_eq!(sanitize_text("가가", 4), "가");
        // Removed characters do not count towards the cap.
        assert_eq!(sanitize_text("\u{1b}가\u{1b}가", 4), "가");
        assert_eq!(sanitize_text("\u{1b}\u{1b}abcd", 4), "abcd");
    }

    #[test]
    fn reads_a_bounded_part_of_a_huge_string() {
        let s = format!("{}tail", "\u{1b}".repeat(64));
        assert_eq!(sanitize_text(&s, 4), "");
        // Unsafe characters after the kept part do not force a copy.
        assert!(matches!(
            sanitize_text("abcd\u{1b}", 4),
            Cow::Borrowed("abcd")
        ));
    }

    #[test]
    fn cut_off_input_does_not_keep_its_memory() {
        let mut s = "x".repeat(1 << 16);
        sanitize_text_in_place(&mut s, 8);
        assert!(s.capacity() < 1024, "{}", s.capacity());

        let mut rows = vec![0u8; 1 << 16];
        sanitize_rows(&mut rows, 2, |_| {});
        assert!(rows.capacity() < 1024, "{}", rows.capacity());

        let mut detail: HashMap<String, String> = (0..1 << 14)
            .map(|i| (i.to_string(), String::new()))
            .collect();
        sanitize_detail(&mut detail);
        assert!(detail.capacity() < 1024, "{}", detail.capacity());
    }

    #[test]
    fn in_place_matches_the_borrowing_form() {
        for (input, max) in [
            ("clean", 16),
            ("clean", 3),
            ("a\u{1b}b\nc", 16),
            ("가가", 4),
        ] {
            let mut s = input.to_string();
            sanitize_text_in_place(&mut s, max);
            assert_eq!(s, sanitize_text(input, max), "{input:?}");
        }
    }

    #[test]
    fn detail_keys_values_and_entry_count_are_bounded() {
        let mut detail: HashMap<String, String> = (0..MAX_DETAIL_ENTRIES + 10)
            .map(|i| (format!("key{i:04}"), "v\u{1b}".to_string()))
            .collect();
        sanitize_detail(&mut detail);
        assert_eq!(detail.len(), MAX_DETAIL_ENTRIES);
        // Sorted order decides what is kept, not hash order.
        assert!(detail.contains_key("key0000") && !detail.contains_key("key0256"));
        assert!(detail.values().all(|v| v == "v"));

        let mut detail = HashMap::from([("k".repeat(MAX_DETAIL_KEY_BYTES + 1), String::new())]);
        sanitize_detail(&mut detail);
        assert!(detail.contains_key(&"k".repeat(MAX_DETAIL_KEY_BYTES)));
    }

    #[test]
    fn a_cleaned_key_does_not_replace_an_existing_entry() {
        let mut detail = HashMap::from([
            ("\u{1b}driver".to_string(), "other".to_string()),
            ("driver".to_string(), "original".to_string()),
            ("\u{1b}new".to_string(), "kept".to_string()),
        ]);
        sanitize_detail(&mut detail);
        assert_eq!(detail.len(), 2);
        assert_eq!(detail["driver"], "original");
        assert_eq!(detail["new"], "kept");
    }

    #[test]
    fn rows_are_truncated_before_they_are_sanitized() {
        let visited = std::cell::Cell::new(0);
        let mut rows = vec!["a\u{1b}".to_string(); 5];
        sanitize_rows(&mut rows, 2, |s| {
            visited.set(visited.get() + 1);
            sanitize_text_in_place(s, 8);
        });
        assert_eq!(rows, ["a", "a"]);
        assert_eq!(visited.get(), 2);
    }
}
