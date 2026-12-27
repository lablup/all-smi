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

use std::borrow::Cow;
use std::io::Write;

use crossterm::{
    queue,
    style::{Color, Print, ResetColor, SetBackgroundColor, SetForegroundColor},
};
use unicode_width::UnicodeWidthChar;

/// Terminal cells taken by a single character: 2 for CJK and most emoji, 0 for
/// combining marks and control characters, 1 for the rest.
pub fn char_display_width(c: char) -> usize {
    c.width().unwrap_or(0)
}

// Helper function to calculate display width of a string, accounting for Unicode characters
pub fn display_width(s: &str) -> usize {
    s.chars().map(char_display_width).sum()
}

/// Calculate the visible width of text containing ANSI escape sequences.
///
/// Crossterm emits CSI sequences for colors and styles. Those bytes do not
/// occupy terminal cells and therefore must not participate in responsive
/// layout calculations.
pub fn ansi_display_width(s: &str) -> usize {
    let mut width = 0;
    let mut chars = s.chars().peekable();

    while let Some(c) = chars.next() {
        if c == '\x1b' {
            skip_ansi_sequence(&mut chars);
        } else if c != '\r' && c != '\n' {
            width += char_display_width(c);
        }
    }

    width
}

/// Truncate ANSI-styled text to at most `max_width` visible terminal cells.
///
/// Escape sequences are copied atomically and do not consume width. A reset
/// sequence is appended only on the truncating path so a clipped colored span
/// cannot leak its style into the next terminal row.
pub fn truncate_ansi_to_width(s: &str, max_width: usize) -> Cow<'_, str> {
    if ansi_display_width(s) <= max_width {
        return Cow::Borrowed(s);
    }

    let mut output = String::with_capacity(s.len().min(max_width.saturating_mul(2)) + 4);
    let mut visible_width = 0;
    let mut chars = s.chars().peekable();

    while let Some(c) = chars.next() {
        if c == '\x1b' {
            output.push(c);
            copy_ansi_sequence(&mut chars, &mut output);
            continue;
        }

        if c == '\r' || c == '\n' {
            break;
        }

        let char_width = char_display_width(c);
        if visible_width + char_width > max_width {
            break;
        }
        output.push(c);
        visible_width += char_width;
    }

    output.push_str("\x1b[0m");
    Cow::Owned(output)
}

fn skip_ansi_sequence(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    let Some(kind) = chars.next() else {
        return;
    };

    match kind {
        '[' => {
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        }
        ']' => {
            let mut previous_was_escape = false;
            for c in chars.by_ref() {
                if c == '\u{7}' || (previous_was_escape && c == '\\') {
                    break;
                }
                previous_was_escape = c == '\x1b';
            }
        }
        _ => {}
    }
}

fn copy_ansi_sequence(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, output: &mut String) {
    let Some(kind) = chars.next() else {
        return;
    };
    output.push(kind);

    match kind {
        '[' => {
            for c in chars.by_ref() {
                output.push(c);
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        }
        ']' => {
            let mut previous_was_escape = false;
            for c in chars.by_ref() {
                output.push(c);
                if c == '\u{7}' || (previous_was_escape && c == '\\') {
                    break;
                }
                previous_was_escape = c == '\x1b';
            }
        }
        _ => {}
    }
}

// Helper function to truncate a string to fit within a given display width.
//
// Returns `Cow::Borrowed` when the string already fits, avoiding allocation.
pub fn truncate_to_width(s: &str, max_width: usize) -> Cow<'_, str> {
    // Fast path: byte length is never smaller than display width
    if s.len() <= max_width {
        return Cow::Borrowed(s);
    }

    // The string is longer than max_width. For ASCII-only content we can
    // simply slice at the byte boundary.
    if s.is_ascii() {
        return Cow::Borrowed(&s[..max_width]);
    }

    // Slow path: walk char-by-char for non-ASCII content.
    let mut current_width = 0;
    let mut byte_end = 0;
    for c in s.chars() {
        let char_width = char_display_width(c);
        if current_width + char_width > max_width {
            break;
        }
        current_width += char_width;
        byte_end += c.len_utf8();
    }

    Cow::Borrowed(&s[..byte_end])
}

/// Drop `cols` display columns from the front of `s` without splitting a
/// character.
///
/// When a wide character straddles the boundary it is dropped whole and the
/// second value is the number of cells to fill: the caller emits that many
/// spaces first so columns stay aligned. It is 1 for a double-width character
/// and 0 when nothing straddles. Zero-width marks that belong to a dropped character
/// are dropped with it.
pub fn skip_display_columns(s: &str, cols: usize) -> (&str, usize) {
    if cols == 0 {
        return (s, 0);
    }

    let mut skipped = 0;
    for (at, c) in s.char_indices() {
        let char_width = char_display_width(c);
        if skipped >= cols && char_width > 0 {
            return (&s[at..], skipped - cols);
        }
        skipped += char_width;
    }

    ("", skipped.saturating_sub(cols))
}

/// Left-align `s` in `width` display columns (space padded, never truncating).
///
/// Use this instead of `{:<width$}`, which counts characters rather than cells.
pub fn pad_to_width(s: &str, width: usize) -> Cow<'_, str> {
    let padding = width.saturating_sub(display_width(s));
    if padding == 0 {
        Cow::Borrowed(s)
    } else {
        Cow::Owned(format!("{s}{:padding$}", ""))
    }
}

/// Cut or pad `s` to exactly `width` display columns.
pub fn fit_to_width(s: &str, width: usize) -> String {
    pad_to_width(&truncate_to_width(s, width), width).into_owned()
}

/// The `width` display columns of `line` that start at column `offset`, padded
/// with spaces so that they overwrite the previous frame.
pub fn visible_columns(line: &str, offset: usize, width: usize) -> String {
    let (rest, pad) = skip_display_columns(line, offset);
    let pad = pad.min(width);
    let mut visible = " ".repeat(pad);
    visible.push_str(&fit_to_width(rest, width - pad));
    visible
}

/// A scrolling name in a field of `width` display columns.
///
/// A name that fits is padded and does not move. A longer one is followed by a
/// three-space gap and itself again, and the window starts at column `offset`
/// of that text (see [`marquee_offset`]).
pub fn marquee_window(text: &str, offset: usize, width: usize) -> String {
    let text_width = display_width(text);
    if text_width <= width {
        return pad_to_width(text, width).into_owned();
    }
    visible_columns(
        &format!("{text}   {text}"),
        offset % (text_width + 3),
        width,
    )
}

// Helper function to format RAM values with appropriate units
pub fn format_ram_value(gb_value: f64) -> String {
    if gb_value >= 1024.0 {
        format!("{:.2}TB", gb_value / 1024.0)
    } else if gb_value < 1.0 {
        // For sub-GB values (like 512MB = 0.5GB), show with 1 decimal place
        format!("{gb_value:.1}GB")
    } else {
        format!("{gb_value:.0}GB")
    }
}

/// Cells of a memory size with its unit, such as `1023.9GB`.
pub const SIZE_CELL_WIDTH: usize = 8;

/// Render a size in the smallest unit from `GB` up whose text fits in `width`
/// cells. `render` gets the number of GB in the unit and the unit's name.
pub fn fit_size_unit(width: usize, render: impl Fn(f64, &str) -> String) -> String {
    let mut text = render(1.0, "GB");
    let mut gb_per_unit = 1.0;
    for unit in ["TB", "PB", "EB"] {
        if text.len() <= width {
            break;
        }
        gb_per_unit *= 1024.0;
        text = render(gb_per_unit, unit);
    }
    text
}

/// `gb` in at most [`SIZE_CELL_WIDTH`] cells: in GB with `decimals`, or with
/// one decimal in the next unit that is short enough.
pub fn format_size_cell(gb: f64, decimals: usize) -> String {
    fit_size_unit(SIZE_CELL_WIDTH, |gb_per_unit, unit| {
        let decimals = if unit == "GB" { decimals } else { 1 };
        format!("{:.decimals$}{unit}", gb / gb_per_unit)
    })
}

/// Write colored text to a terminal buffer.
///
/// When `width` is `None` (the common hot-path case), the text is printed
/// directly without any intermediate `String` allocation. When `width` is
/// `Some(w)`, the text is padded or truncated to exactly `w` terminal cells.
pub fn print_colored_text<W: Write>(
    stdout: &mut W,
    text: &str,
    fg_color: Color,
    bg_color: Option<Color>,
    width: Option<usize>,
) {
    match width {
        Some(w) => {
            // Width-adjusted path: only allocate when padding/truncation is needed
            let truncated = truncate_to_width(text, w);
            let adjusted = pad_to_width(&truncated, w);

            if let Some(bg) = bg_color {
                queue!(
                    stdout,
                    SetForegroundColor(fg_color),
                    SetBackgroundColor(bg),
                    Print(adjusted.as_ref()),
                    ResetColor
                )
                .unwrap();
            } else {
                queue!(
                    stdout,
                    SetForegroundColor(fg_color),
                    Print(adjusted.as_ref()),
                    ResetColor
                )
                .unwrap();
            }
        }
        None => {
            // Hot path: no width adjustment, print text directly without allocation
            if let Some(bg) = bg_color {
                queue!(
                    stdout,
                    SetForegroundColor(fg_color),
                    SetBackgroundColor(bg),
                    Print(text),
                    ResetColor
                )
                .unwrap();
            } else {
                queue!(
                    stdout,
                    SetForegroundColor(fg_color),
                    Print(text),
                    ResetColor
                )
                .unwrap();
            }
        }
    }
}

/// Marquee start position for a name of `text_width` cells on frame
/// `frame_counter`.
///
/// The marquee advances one cell every
/// [`AppConfig::SCROLL_UPDATE_FREQUENCY`] drawn frames and wraps after
/// `text_width + 3` steps (the name, a three-space gap, then the name
/// again). Every row derives its offset from the shared frame counter,
/// so no per-host or per-GPU scroll state has to be stored or pruned.
/// Renderers ignore the offset for names short enough to fit.
pub fn marquee_offset(frame_counter: u64, text_width: usize) -> usize {
    let step = frame_counter / crate::common::config::AppConfig::SCROLL_UPDATE_FREQUENCY;
    (step % (text_width as u64 + 3)) as usize
}

/// Assert that a rendered frame holds no control character or escape sequence
/// other than the kinds the renderers emit themselves.
///
/// Allowed are CR, LF, and an ESC that starts a CSI sequence ending in a final
/// byte crossterm uses for colour, cursor movement, or clearing. Everything
/// else that [`is_terminal_unsafe`] covers fails. An injected sequence of an
/// allowed kind looks the same as a renderer's own, so a test should inject
/// something else (a bare ESC, BEL) to detect a leak.
///
/// [`is_terminal_unsafe`]: crate::parsing::sanitize::is_terminal_unsafe
#[cfg(test)]
#[track_caller]
pub(crate) fn assert_only_renderer_escapes(frame: &str) {
    let mut rest = frame.char_indices();
    while let Some((at, c)) = rest.next() {
        if c == '\x1b' {
            let body = &frame[at + 1..];
            let is_final = |c: char| ('@'..='~').contains(&c);
            let end = body
                .strip_prefix('[')
                .and_then(|params| params.find(|c: char| !matches!(c, '0'..='9' | ';' | '?')))
                .map(|len| len + 1);
            let final_byte = end.and_then(|end| body[end..].chars().next());
            assert!(
                final_byte.is_some_and(|c| is_final(c) && "mABCDEFGHJKdhl".contains(c)),
                "escape at byte {at} was not emitted by a renderer: {:?}",
                body.chars().take(16).collect::<String>()
            );
            // Skip the sequence, which is ASCII: `[`, parameters, final byte.
            for _ in 0..=end.unwrap_or(0) {
                rest.next();
            }
        } else if c != '\r' && c != '\n' {
            assert!(
                !crate::parsing::sanitize::is_terminal_unsafe(c),
                "unsafe character {c:?} at byte {at}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------------
    // assert_only_renderer_escapes: the helper itself
    // -----------------------------------------------------------------------

    #[test]
    fn renderer_escape_check_accepts_renderer_output() {
        let mut frame = Vec::new();
        print_colored_text(&mut frame, "가 text", Color::Red, Some(Color::Blue), None);
        queue!(
            frame,
            Print("\r\n"),
            crossterm::cursor::MoveTo(3, 4),
            crossterm::terminal::Clear(crossterm::terminal::ClearType::UntilNewLine)
        )
        .unwrap();
        assert_only_renderer_escapes(std::str::from_utf8(&frame).unwrap());
    }

    #[test]
    fn renderer_escape_check_rejects_everything_else() {
        for frame in [
            "\x1b",
            "\x1b[",
            "\x1b[3",
            "\x1b]x",
            "\x1bc",
            "\x1b[1q",
            "\x1b[1\x1b[0m",
            "a\x07",
            "a\tb",
            "a\u{9b}",
            "a\u{202e}",
        ] {
            assert!(
                std::panic::catch_unwind(|| assert_only_renderer_escapes(frame)).is_err(),
                "{frame:?} was accepted"
            );
        }
    }

    // -----------------------------------------------------------------------
    // truncate_to_width: correctness and allocation behavior
    // -----------------------------------------------------------------------

    #[test]
    fn test_truncate_to_width_short_string_borrows() {
        let s = "hello";
        let result = truncate_to_width(s, 10);
        // Should borrow, not allocate
        assert!(matches!(result, Cow::Borrowed(_)));
        assert_eq!(&*result, "hello");
    }

    #[test]
    fn test_truncate_to_width_exact_fit_borrows() {
        let s = "hello";
        let result = truncate_to_width(s, 5);
        assert!(matches!(result, Cow::Borrowed(_)));
        assert_eq!(&*result, "hello");
    }

    #[test]
    fn test_truncate_to_width_truncates_ascii() {
        let s = "hello world";
        let result = truncate_to_width(s, 5);
        // ASCII fast path: should borrow a slice
        assert!(matches!(result, Cow::Borrowed(_)));
        assert_eq!(&*result, "hello");
    }

    #[test]
    fn test_truncate_to_width_empty_string() {
        let result = truncate_to_width("", 5);
        assert!(matches!(result, Cow::Borrowed(_)));
        assert_eq!(&*result, "");
    }

    #[test]
    fn test_truncate_to_width_zero_width() {
        let result = truncate_to_width("hello", 0);
        assert_eq!(&*result, "");
    }

    #[test]
    fn test_truncate_to_width_unicode_arrows() {
        // Arrows have display width 1 each
        let s = "↑↓←→abc";
        let result = truncate_to_width(s, 4);
        assert_eq!(&*result, "↑↓←→");
    }

    // -----------------------------------------------------------------------
    // display_width
    // -----------------------------------------------------------------------

    #[test]
    fn test_display_width_ascii() {
        assert_eq!(display_width("hello"), 5);
    }

    #[test]
    fn test_display_width_arrows() {
        assert_eq!(display_width("↑↓"), 2);
    }

    #[test]
    fn display_width_counts_terminal_cells() {
        assert_eq!(display_width("한"), 2);
        assert_eq!(display_width("🚀"), 2);
        assert_eq!(display_width("e\u{301}"), 1);
        assert_eq!(display_width("│─█⣿…"), 5);
    }

    #[test]
    fn truncate_to_width_never_exceeds_the_width_with_wide_characters() {
        assert_eq!(truncate_to_width("한국어", 3), "한");
        assert_eq!(truncate_to_width("한국어", 4), "한국");
    }

    // -----------------------------------------------------------------------
    // skip_display_columns and pad_to_width
    // -----------------------------------------------------------------------

    #[test]
    fn skip_display_columns_keeps_every_remaining_column_in_place() {
        for s in ["CPU% MEM%", "CPU%↓ ←→", "a한국b어🚀", "e\u{301}한x"] {
            let width = display_width(s);
            for cols in 0..=width + 2 {
                let (rest, pad) = skip_display_columns(s, cols);
                // `rest` is a `&str`, so it cannot start inside a character;
                // it must also be a suffix that ends at the same column.
                assert!(s.ends_with(rest), "{s:?} at {cols}");
                assert_eq!(
                    pad + display_width(rest),
                    width.saturating_sub(cols),
                    "{s:?} at {cols}"
                );
            }
        }
    }

    #[test]
    fn skip_display_columns_pads_for_a_straddling_wide_character() {
        assert_eq!(skip_display_columns("한국", 0), ("한국", 0));
        assert_eq!(skip_display_columns("한국", 1), ("국", 1));
        assert_eq!(skip_display_columns("한국", 2), ("국", 0));
        assert_eq!(skip_display_columns("한국", 3), ("", 1));
        assert_eq!(skip_display_columns("한국", 4), ("", 0));
        // A combining mark goes with the character it belongs to.
        assert_eq!(skip_display_columns("e\u{301}x", 1), ("x", 0));
    }

    #[test]
    fn pad_to_width_counts_cells_and_never_truncates() {
        assert_eq!(pad_to_width("ab", 4), "ab  ");
        assert_eq!(pad_to_width("한", 4), "한  ");
        assert!(matches!(pad_to_width("한국", 4), Cow::Borrowed("한국")));
        assert!(matches!(pad_to_width("한국어", 4), Cow::Borrowed(_)));
    }

    #[test]
    fn marquee_window_of_an_ascii_name_is_a_plain_slice() {
        assert_eq!(marquee_window("host", 0, 9), "host     ");
        assert_eq!(marquee_window("host", 99, 9), "host     ");
        assert_eq!(marquee_window("localhost", 4, 9), "localhost");
        for name in ["very-long-hostname", "ten-chars!"] {
            let extended = format!("{name}   {name}");
            let cycle = name.len() + 3;
            for offset in 0..cycle * 2 {
                let start = offset % cycle;
                assert_eq!(
                    marquee_window(name, offset, 9),
                    extended[start..start + 9],
                    "{name} at {offset}"
                );
            }
        }
    }

    #[test]
    fn marquee_window_of_a_wide_name_always_fills_the_field() {
        for name in ["서울-서버-노드", "한국", "a한b국c어d", "モデル名モデル名"]
        {
            let cycle = display_width(name) + 3;
            for offset in 0..cycle {
                let window = marquee_window(name, offset, 9);
                assert_eq!(display_width(&window), 9, "{name} at {offset}: {window:?}");
                assert!(!window.trim().is_empty(), "{name} at {offset}");
            }
            assert_eq!(marquee_window(name, cycle, 9), marquee_window(name, 0, 9));
        }
        assert_eq!(marquee_window("서울-서버-노드", 1, 9), " 울-서버-");
    }

    #[test]
    fn print_colored_text_fills_the_requested_cells() {
        for text in ["ab", "abcdefgh", "한", "한국어", "↓↓"] {
            let mut out = Vec::new();
            print_colored_text(&mut out, text, Color::White, None, Some(5));
            let out = String::from_utf8(out).unwrap();
            assert_eq!(ansi_display_width(&out), 5, "{text:?}");
        }
    }

    #[test]
    fn test_display_width_empty() {
        assert_eq!(display_width(""), 0);
    }

    #[test]
    fn test_ansi_display_width_ignores_style_sequences() {
        assert_eq!(ansi_display_width("\x1b[31mGPU 42%\x1b[0m"), 7);
        assert_eq!(ansi_display_width("\x1b]0;title\u{7}CPU"), 3);
    }

    #[test]
    fn test_truncate_ansi_to_width_preserves_complete_sequences() {
        let input = "\x1b[31mGPU 42%\x1b[0m trailing";
        let truncated = truncate_ansi_to_width(input, 7);

        assert_eq!(ansi_display_width(&truncated), 7);
        assert!(truncated.starts_with("\x1b[31mGPU 42%"));
        assert!(truncated.ends_with("\x1b[0m"));
        assert!(!truncated.contains("trailing"));
    }

    #[test]
    fn test_truncate_ansi_to_width_borrows_when_text_fits() {
        let input = "\x1b[32mok\x1b[0m";
        assert!(matches!(truncate_ansi_to_width(input, 2), Cow::Borrowed(_)));
    }

    // -----------------------------------------------------------------------
    // format_size_cell
    // -----------------------------------------------------------------------

    #[test]
    fn size_cells_change_the_unit_instead_of_overflowing() {
        assert_eq!(format_size_cell(16.0, 0), "16GB");
        assert_eq!(format_size_cell(9999.9, 1), "9999.9GB");
        assert_eq!(format_size_cell(10240.0, 1), "10.0TB");
        assert_eq!(format_size_cell(999_999.0, 0), "999999GB");
        assert_eq!(format_size_cell(1024.0 * 1024.0, 0), "1024.0TB");
        let largest = u64::MAX as f64 / (1024.0 * 1024.0 * 1024.0);
        assert_eq!(format_size_cell(largest, 0), "16.0EB");
        assert_eq!(format_size_cell(largest, 1), "16.0EB");
    }

    // -----------------------------------------------------------------------
    // format_ram_value
    // -----------------------------------------------------------------------

    #[test]
    fn test_format_ram_value_gb() {
        assert_eq!(format_ram_value(16.0), "16GB");
    }

    #[test]
    fn test_format_ram_value_tb() {
        assert_eq!(format_ram_value(2048.0), "2.00TB");
    }

    #[test]
    fn test_format_ram_value_sub_gb() {
        assert_eq!(format_ram_value(0.5), "0.5GB");
    }

    // -----------------------------------------------------------------------
    // Throughput measurement
    // -----------------------------------------------------------------------

    #[test]
    fn test_truncate_to_width_throughput() {
        let long_string = "a".repeat(200);
        let start = std::time::Instant::now();
        for _ in 0..100_000 {
            let _ = truncate_to_width(&long_string, 80);
        }
        let elapsed = start.elapsed();
        // 100k truncations should complete well under 1 second
        assert!(
            elapsed.as_millis() < 1000,
            "truncate_to_width throughput too slow: {elapsed:?}"
        );
    }

    #[test]
    fn marquee_offset_steps_per_update_and_wraps_after_len_plus_three() {
        use crate::common::config::AppConfig;
        let freq = AppConfig::SCROLL_UPDATE_FREQUENCY;
        let len = 20;
        // Step 0 holds for the first `freq` frames.
        assert_eq!(marquee_offset(0, len), 0);
        assert_eq!(marquee_offset(freq - 1, len), 0);
        // One character per `freq` frames.
        assert_eq!(marquee_offset(freq, len), 1);
        assert_eq!(marquee_offset(freq * 2, len), 2);
        // Last position before the wrap, then back to the start.
        assert_eq!(marquee_offset(freq * (len as u64 + 2), len), len + 2);
        assert_eq!(marquee_offset(freq * (len as u64 + 3), len), 0);
        assert_eq!(marquee_offset(freq * (len as u64 + 4), len), 1);
    }
}
