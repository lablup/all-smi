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

use std::io::Write;

use crossterm::{queue, style::Color, style::Print};

use crate::storage::info::StorageInfo;
use crate::ui::renderers::utils::HOSTNAME_WIDTH;
use crate::ui::text::{fit_to_width, format_size_cell, marquee_window, print_colored_text};
use crate::ui::widgets::draw_bar;

/// Render storage information including mount point, total space, used space, and utilization
pub fn print_storage_info<W: Write>(
    stdout: &mut W,
    _index: usize,
    info: &StorageInfo,
    width: usize,
    hostname_scroll_offset: usize,
    show_hostname: bool,
) {
    // Convert bytes to appropriate units
    let total_gb = info.total_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    let available_gb = info.available_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    let used_gb = total_gb - available_gb;

    // Calculate usage percentage
    let usage_percent = if total_gb > 0.0 {
        (used_gb / total_gb) * 100.0
    } else {
        0.0
    };

    // Format size with appropriate units
    let format_size = |gb: f64| -> String {
        let tb = gb / 1024.0;
        if (1.0..9999.95).contains(&tb) {
            format!("{tb:.1}TB")
        } else {
            format_size_cell(gb, 0)
        }
    };

    // Print Disk info line
    print_colored_text(stdout, "Disk ", Color::Cyan, None, None);
    print_colored_text(
        stdout,
        &fit_to_width(&info.mount_point, 15),
        Color::White,
        None,
        None,
    );
    if show_hostname {
        let hostname_display =
            marquee_window(&info.hostname, hostname_scroll_offset, HOSTNAME_WIDTH);
        print_colored_text(stdout, " @ ", Color::DarkGreen, None, None);
        print_colored_text(stdout, &hostname_display, Color::White, None, None);
    }
    print_colored_text(stdout, " Total:", Color::Green, None, None);
    print_colored_text(
        stdout,
        &format!("{:>8}", format_size(total_gb)),
        Color::White,
        None,
        None,
    );
    print_colored_text(stdout, " Used:", Color::Red, None, None);
    print_colored_text(
        stdout,
        &format!("{:>8}", format_size(used_gb)),
        Color::White,
        None,
        None,
    );
    print_colored_text(stdout, " Util:", Color::Magenta, None, None);
    print_colored_text(
        stdout,
        &format!("{usage_percent:>5.1}%"),
        Color::White,
        None,
        None,
    );
    queue!(stdout, Print("\r\n")).unwrap();

    // Calculate gauge widths with 5 char padding on each side
    let available_width = width.saturating_sub(10); // 5 padding each side

    let gauge_width = available_width;

    // Calculate actual space used and dynamic right padding
    let total_gauge_width = gauge_width;
    let left_padding = 5;
    let right_padding = width - left_padding - total_gauge_width;

    print_colored_text(stdout, "     ", Color::White, None, None); // 5 char left padding

    // Just Used gauge (matching the other lists format)
    draw_bar(
        stdout,
        "Used",
        usage_percent,
        100.0,
        gauge_width,
        Some(format_size(used_gb)),
    );

    print_colored_text(stdout, &" ".repeat(right_padding), Color::White, None, None); // dynamic right padding
    queue!(stdout, Print("\r\n")).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::info::StorageInfo;

    fn make_storage_info(hostname: &str, mount_point: &str) -> StorageInfo {
        StorageInfo {
            mount_point: mount_point.to_string(),
            total_bytes: 500 * 1024 * 1024 * 1024,
            available_bytes: 200 * 1024 * 1024 * 1024,
            host_id: "localhost".to_string(),
            hostname: hostname.to_string(),
            index: 0,
        }
    }

    #[test]
    fn test_print_storage_info_with_hostname() {
        let info = make_storage_info("myhost", "/");
        let mut buf: Vec<u8> = Vec::new();
        print_storage_info(&mut buf, 0, &info, 120, 0, true);
        let output = String::from_utf8_lossy(&buf);
        assert!(output.contains("myhost"));
        assert!(!buf.is_empty());
    }

    #[test]
    fn test_print_storage_info_without_hostname() {
        let info = make_storage_info("myhost", "/");
        let mut buf: Vec<u8> = Vec::new();
        print_storage_info(&mut buf, 0, &info, 120, 0, false);
        let output = String::from_utf8_lossy(&buf);
        // hostname is suppressed in local mode
        assert!(!output.contains("@ myhost"));
        assert!(!buf.is_empty());
    }

    #[test]
    fn test_print_storage_info_long_mount_point_truncated() {
        let info = make_storage_info("host", "/very/long/mount/point/path/here");
        let mut buf: Vec<u8> = Vec::new();
        print_storage_info(&mut buf, 0, &info, 120, 0, false);
        assert!(!buf.is_empty());
    }

    #[test]
    fn wide_mount_point_and_hostname_keep_the_columns_in_place() {
        for mount in ["/", "/데이터/학습/모델/저장소", "/데이터"] {
            for hostname in ["host", "서울-서버-노드"] {
                for step in 0..20 {
                    let info = make_storage_info(hostname, mount);
                    let mut buf = Vec::new();
                    print_storage_info(&mut buf, 0, &info, 120, step, true);
                    let output = String::from_utf8(buf).unwrap();
                    let before_total = output.split(" Total:").next().unwrap();
                    // "Disk ", the mount point, " @ ", and the host name.
                    assert_eq!(
                        crate::ui::text::ansi_display_width(before_total),
                        5 + 15 + 3 + 9,
                        "{output:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_print_storage_info_long_hostname_scrolls() {
        let info = make_storage_info("very-long-hostname-value", "/data");
        let mut buf: Vec<u8> = Vec::new();
        print_storage_info(&mut buf, 0, &info, 120, 5, true);
        assert!(!buf.is_empty());
    }

    #[test]
    fn test_print_storage_info_does_not_panic_zero_total() {
        let mut info = make_storage_info("host", "/");
        info.total_bytes = 0;
        info.available_bytes = 0;
        let mut buf: Vec<u8> = Vec::new();
        // Should not panic even when total_bytes is zero
        print_storage_info(&mut buf, 0, &info, 80, 0, false);
        assert!(!buf.is_empty());
    }

    #[test]
    fn petabytes_of_storage_do_not_move_the_columns() {
        let first_row = |total_bytes, available_bytes| {
            let mut info = make_storage_info("host", "/data");
            info.total_bytes = total_bytes;
            info.available_bytes = available_bytes;
            let mut buf: Vec<u8> = Vec::new();
            print_storage_info(&mut buf, 0, &info, 120, 0, false);
            let output = String::from_utf8(buf).unwrap();
            output.lines().next().unwrap().to_string()
        };
        let width = |row: &str| crate::ui::text::ansi_display_width(row);
        let usual = first_row(500 << 30, 200 << 30);
        assert!(first_row(2 << 40, 1 << 40).contains("   2.0TB"));
        for total in [1 << 50, 20 << 50, u64::MAX] {
            let row = first_row(total, 0);
            assert_eq!(width(&row), width(&usual), "{row:?}");
        }
        assert!(first_row(20 << 50, 0).contains("  20.0PB"));
    }

    #[test]
    fn test_print_storage_info_terabyte_display() {
        let info = StorageInfo {
            mount_point: "/data".to_string(),
            total_bytes: 2 * 1024 * 1024 * 1024 * 1024, // 2 TB
            available_bytes: 1024 * 1024 * 1024 * 1024, // 1 TB available
            host_id: "localhost".to_string(),
            hostname: "host".to_string(),
            index: 0,
        };
        let mut buf: Vec<u8> = Vec::new();
        print_storage_info(&mut buf, 0, &info, 120, 0, false);
        let output = String::from_utf8_lossy(&buf);
        // Should render TB units
        assert!(output.contains("TB") || output.contains("GB"));
        assert!(!buf.is_empty());
    }
}
