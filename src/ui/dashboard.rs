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

use crate::metrics::gpu_readings;
use crate::ui::buffer::BufferWriter;
use crate::ui::led_grid;
use crate::ui::remote_sparkline_panel;
use crate::ui::text::{fit_to_width, format_ram_value, print_colored_text};
use crate::ui::totals::saturating_sum;
use crate::ui::view_state::ViewState;

pub fn draw_system_view<W: Write>(stdout: &mut W, state: &dyn ViewState, cols: u16) {
    let box_width = (cols as usize).min(80);

    // Calculate cluster statistics
    let is_local_mode = state.is_local_mode();
    let total_nodes = if is_local_mode {
        1 // Local mode has 1 node
    } else {
        // Count only host tabs — `state.tabs()` also carries the reserved
        // cluster-level entries (All, Users, Topology). Counting them as
        // nodes is what caused `50/52` on a 50-host cluster.
        crate::ui::tabs::host_tab_count(state.tabs())
    };
    let live_nodes = if is_local_mode {
        1 // Local node is always considered live
    } else {
        state
            .connection_status()
            .values()
            .filter(|status| status.is_connected)
            .count()
    };
    let total_gpus = state.gpu_info().len();

    // Check if we're on Apple Silicon. The native reader writes the
    // architecture detail under the lowercase "architecture" key
    // (see device/readers/apple_silicon_native.rs); previously this lookup
    // used "Architecture" and never matched, so the special-case path
    // (thermal pressure display, unified memory totals, etc.) was dead.
    let is_apple_silicon = gpu_readings::has_apple_silicon(state.gpu_info());

    // Calculate GPU cores/count based on mode
    // - Remote mode: show number of GPUs in the cluster
    // - Local Apple Silicon: show actual GPU core count
    // - Local non-Apple Silicon: show number of GPUs
    let gpu_cores_display = if !is_local_mode {
        // Remote mode: show total number of GPUs
        total_gpus as u64
    } else if is_apple_silicon {
        // Local Apple Silicon: show actual GPU core count
        saturating_sum(
            state
                .gpu_info()
                .iter()
                .map(|gpu| gpu.gpu_core_count.unwrap_or(0)),
        )
    } else {
        // Local non-Apple Silicon: show number of GPUs
        total_gpus as u64
    };

    let total_memory_gb = if is_apple_silicon {
        // Use system RAM for Apple Silicon
        saturating_sum(state.memory_info().iter().map(|memory| memory.total_bytes)) as f64
            / (1024.0 * 1024.0 * 1024.0)
    } else {
        // Use GPU memory for other platforms
        saturating_sum(state.gpu_info().iter().map(|gpu| gpu.total_memory)) as f64
            / (1024.0 * 1024.0 * 1024.0)
    };

    // Calculate total power
    // For Apple Silicon: use combined power (CPU + GPU + ANE) from native
    // metrics, or nothing when the CPU has no reading
    // For other platforms: sum GPU power consumption
    let total_power_watts = gpu_readings::view_power_watts(state.gpu_info(), is_local_mode);

    // Calculate total CPU cores
    let total_cpu_cores = saturating_sum(state.cpu_info().iter().map(|cpu| {
        if let Some(apple_info) = &cpu.apple_silicon_info {
            // All three Apple Silicon tiers are physical cores; the old
            // P+E sum dropped the Super cluster on M5 Pro/Max and base M5.
            apple_info.total_cores()
        } else {
            cpu.total_cores
        }
    }));

    // Calculate total system memory
    let total_system_memory_gb =
        saturating_sum(state.memory_info().iter().map(|memory| memory.total_bytes)) as f64
            / (1024.0 * 1024.0 * 1024.0);

    let used_system_memory_gb =
        saturating_sum(state.memory_info().iter().map(|memory| memory.used_bytes)) as f64
            / (1024.0 * 1024.0 * 1024.0);

    // Calculate averages. These skip devices with no reading rather than
    // folding a sentinel in, and render N/A when nothing reported at all —
    // an average over zero reporting GPUs is not 0% (issue #325).
    let avg_utilization = gpu_readings::mean_utilization(state.gpu_info());

    // Average GPU temperature in °C — shown identically on every platform.
    // On Apple Silicon, gpu.temperature is sourced from the SMC CPU die sensor
    // (CPU/GPU share the same SoC die), so this is a real die temperature
    // rather than the qualitative thermal-pressure text we used to show.
    let avg_temperature = gpu_readings::mean_temperature(state.gpu_info());
    let avg_temperature_display = match avg_temperature {
        Some(temp) => format!("{temp:.0}°C"),
        None => "N/A".to_string(),
    };

    // The second-row temperature cell is platform-dependent:
    // - On Apple Silicon (single SoC die) standard deviation is meaningless,
    //   so we surface NSProcessInfo's thermal pressure level instead — that
    //   qualitative reading is the only OS-blessed thermal hint Apple exposes.
    // - On multi-GPU platforms we keep the cross-GPU temperature spread.
    let (temp_secondary_label, temp_secondary_display) = if is_apple_silicon && total_gpus > 0 {
        let thermal_pressure = state
            .gpu_info()
            .first()
            .and_then(|gpu| gpu.detail.get("thermal_pressure"))
            .cloned()
            .unwrap_or_else(|| "Unknown".to_string());
        ("Thermal", thermal_pressure)
    } else {
        let display = match gpu_readings::temperature_std_dev(state.gpu_info()) {
            Some(sd) => format!("±{sd:.1}°C"),
            // Fewer than two devices reported a temperature, so the spread
            // is undefined. Preserves the previous "±0.0°C" for the
            // single-GPU case, which callers read as "no spread".
            None if total_gpus <= 1 => "±0.0°C".to_string(),
            None => "N/A".to_string(),
        };
        ("Temp. Stdev", display)
    };

    // Average over the devices that reported power, not over every device:
    // a multi-die board (ATOM Max) reports its power on one die, and the
    // others read absent. Apple Silicon keeps its previous meaning, the
    // combined CPU+GPU+ANE figure of its single GPU row.
    let avg_power = if is_apple_silicon {
        total_power_watts
            .filter(|_| total_gpus > 0)
            .map(|watts| watts / total_gpus as f64)
    } else {
        gpu_readings::mean_power_watts(state.gpu_info())
    };
    let avg_power_display = match avg_power {
        Some(watts) => format!("{watts:.1}W"),
        None => "N/A".to_string(),
    };

    // Calculate used GPU memory in GB
    let used_gpu_memory_gb = if is_apple_silicon {
        // Use system RAM for Apple Silicon
        saturating_sum(state.memory_info().iter().map(|memory| memory.used_bytes)) as f64
            / (1024.0 * 1024.0 * 1024.0)
    } else {
        // Use GPU memory for other platforms
        saturating_sum(state.gpu_info().iter().map(|gpu| gpu.used_memory)) as f64
            / (1024.0 * 1024.0 * 1024.0)
    };

    // Render dashboard card rows into a buffer so we can interleave with
    // the LED grid in remote mode.
    let card_lines = {
        let mut buf = BufferWriter::new();

        // First row: | Nodes | Total RAM | GPU Cores | Total GPU RAM | Avg. Temp | Total Power |
        print_dashboard_row(
            &mut buf,
            &[
                (
                    "Nodes",
                    format!("{live_nodes}/{total_nodes}"),
                    Color::Yellow,
                ),
                (
                    "Total RAM",
                    format_ram_value(total_system_memory_gb),
                    Color::Green,
                ),
                ("GPU Cores", format!("{gpu_cores_display}"), Color::Cyan),
                ("Total VRAM", format_ram_value(total_memory_gb), Color::Blue),
                ("Avg. Temp", avg_temperature_display, Color::Magenta),
                (
                    "Total Power",
                    total_power_watts.map_or_else(
                        || "N/A".to_string(),
                        |watts| format!("{:.1}kW", watts / 1000.0),
                    ),
                    Color::Red,
                ),
            ],
            box_width,
        );

        // Second row: | CPU Cores | Used RAM | GPU Util | Used GPU RAM | Temp Stdev | Avg. Power |
        print_dashboard_row(
            &mut buf,
            &[
                ("CPU Cores", format!("{total_cpu_cores}"), Color::Cyan),
                (
                    "Used RAM",
                    format_ram_value(used_system_memory_gb),
                    Color::Green,
                ),
                (
                    "GPU Util",
                    match avg_utilization {
                        Some(util) => format!("{util:.1}%"),
                        None => "N/A".to_string(),
                    },
                    Color::Blue,
                ),
                (
                    "Used VRAM",
                    format_ram_value(used_gpu_memory_gb),
                    Color::Blue,
                ),
                (temp_secondary_label, temp_secondary_display, Color::Magenta),
                ("Avg. Power", avg_power_display, Color::Red),
            ],
            box_width,
        );

        let raw = buf.get_buffer().to_string();
        raw.split("\r\n")
            .filter(|line| !line.is_empty())
            .map(String::from)
            .collect::<Vec<_>>()
    };

    // In remote mode, render LED grid beside the dashboard cards
    if !is_local_mode {
        // Dashboard cards occupy ~85 columns (1 border + 6 * 14 chars).
        // LED grid fills the remaining width.
        const CARD_COLUMNS: usize = 85;
        let grid_gap = 2; // space between cards and grid
        let grid_width = (cols as usize).saturating_sub(CARD_COLUMNS + grid_gap);
        let grid_lines = led_grid::render_led_grid_lines(state, grid_width, card_lines.len());

        for (i, card_line) in card_lines.iter().enumerate() {
            stdout.write_all(card_line.as_bytes()).unwrap();
            // Gap between cards and grid
            print_colored_text(stdout, &" ".repeat(grid_gap), Color::White, None, None);
            led_grid::write_led_row(stdout, &grid_lines, i, grid_width);
            queue!(stdout, Print("\r\n")).unwrap();
        }
    } else {
        // Local mode: just output the card lines as-is
        for card_line in &card_lines {
            stdout.write_all(card_line.as_bytes()).unwrap();
            queue!(stdout, Print("\r\n")).unwrap();
        }
    }
}

pub fn draw_dashboard_items<W: Write>(stdout: &mut W, state: &dyn ViewState, cols: u16) {
    // Print separator
    let separator = "\u{2500}".repeat(cols as usize);
    print_colored_text(stdout, &separator, Color::DarkGrey, None, None);
    queue!(stdout, Print("\r\n")).unwrap();

    // Remote mode: full-width braille sparkline panel replaces the old
    // split node-list + bar-chart layout.
    remote_sparkline_panel::draw_remote_sparkline_panel(stdout, state, cols);
}

fn print_dashboard_row<W: Write>(
    stdout: &mut W,
    items: &[(&str, String, Color)],
    _total_width: usize,
) {
    const ITEM_WIDTH: usize = 15; // Fixed width for each dashboard item

    // Print labels row
    print_colored_text(stdout, "│", Color::DarkGrey, None, None);
    for (label, _, color) in items {
        // Truncate label if too long, ensuring it fits in 15 characters minus padding and separator
        let max_label_len = ITEM_WIDTH.saturating_sub(3);
        let formatted_label = format!(" {}", fit_to_width(label, max_label_len));
        print_colored_text(stdout, &formatted_label, *color, None, None);
        print_colored_text(stdout, "│", Color::DarkGrey, None, None);
    }
    queue!(stdout, Print("\r\n")).unwrap();

    // Print values row
    print_colored_text(stdout, "│", Color::DarkGrey, None, None);
    for (_, value, _) in items {
        // Truncate value if too long, ensuring it fits in 15 characters minus padding and separator
        let max_value_len = ITEM_WIDTH.saturating_sub(3);
        let formatted_value = format!(" {}", fit_to_width(value, max_value_len));
        print_colored_text(stdout, &formatted_value, Color::White, None, None);
        print_colored_text(stdout, "│", Color::DarkGrey, None, None);
    }
    queue!(stdout, Print("\r\n")).unwrap();
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_state::{AppState, ConnectionStatus};
    use crate::device::{AppleSiliconCpuInfo, CpuPlatformType, GpuInfo};
    use std::collections::HashMap;

    fn make_apple_silicon_cpu(s: u32, p: u32, e: u32) -> crate::device::CpuInfo {
        crate::device::CpuInfo {
            host_id: "localhost".to_string(),
            hostname: "localhost".to_string(),
            cpu_model: "Apple M5".to_string(),
            architecture: "arm64".to_string(),
            platform_type: CpuPlatformType::AppleSilicon,
            socket_count: 1,
            total_cores: s + p + e,
            total_threads: s + p + e,
            max_frequency_mhz: 4200,
            utilization: 10.0,
            apple_silicon_info: Some(AppleSiliconCpuInfo {
                s_core_count: s,
                p_core_count: p,
                e_core_count: e,
                gpu_core_count: 10,
                s_core_utilization: 40.0,
                p_core_utilization: 0.0,
                e_core_utilization: 20.0,
                ane_ops_per_second: None,
                s_cluster_frequency_mhz: Some(4200),
                p_cluster_frequency_mhz: None,
                e_cluster_frequency_mhz: Some(2800),
                s_core_l2_cache_mb: Some(16),
                p_core_l2_cache_mb: None,
                e_core_l2_cache_mb: Some(8),
            }),
            ..crate::device::CpuInfo::test_default()
        }
    }

    fn strip_ansi(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut in_escape = false;
        for c in s.chars() {
            if in_escape {
                if c == 'm' {
                    in_escape = false;
                }
            } else if c == '\u{1b}' {
                in_escape = true;
            } else {
                out.push(c);
            }
        }
        out
    }

    /// Read the value printed in the `CPU Cores` dashboard cell.
    fn cpu_cores_cell(state: &AppState) -> String {
        let rendered = strip_ansi(&render_system_view(state));
        let lines: Vec<&str> = rendered.split("\r\n").collect();
        let label_row = lines
            .iter()
            .position(|line| line.contains("CPU Cores"))
            .expect("CPU Cores label row");
        lines[label_row + 1]
            .split('│')
            .map(str::trim)
            .nth(1)
            .expect("CPU Cores value cell")
            .to_string()
    }

    /// The host summary counts every physical core. The old P+E sum dropped
    /// the Super cluster on M5 Pro/Max and base M5.
    #[test]
    fn cpu_cores_include_super_tier() {
        let mut state = make_local_state();
        state.cpu_info.push(make_apple_silicon_cpu(4, 0, 6));
        assert_eq!(cpu_cores_cell(&state), "10");

        state.cpu_info[0] = make_apple_silicon_cpu(6, 12, 0);
        assert_eq!(cpu_cores_cell(&state), "18");

        state.cpu_info[0] = make_apple_silicon_cpu(0, 8, 4);
        assert_eq!(cpu_cores_cell(&state), "12");
    }

    #[test]
    fn dashboard_cells_cut_multibyte_text_between_characters() {
        let mut buf = BufferWriter::new();
        let items = [
            (
                "온도 압력 상태 표시",
                "심각한 상태입니다".to_string(),
                Color::Red,
            ),
            ("↑↓↑↓↑↓", "±±±±±±±±±".to_string(), Color::Red),
            ("Thermal", "Nominal".to_string(), Color::Red),
        ];
        print_dashboard_row(&mut buf, &items, 80);
        for line in buf.get_buffer().lines() {
            assert_eq!(crate::ui::text::ansi_display_width(line), 1 + 3 * 14);
        }
    }

    #[test]
    fn extreme_device_values_do_not_overflow_the_totals() {
        for is_local_mode in [true, false] {
            let mut state = make_remote_state(2);
            state.is_local_mode = is_local_mode;
            for gpu in &mut state.gpu_info {
                gpu.total_memory = u64::MAX;
                gpu.used_memory = u64::MAX;
            }
            let mut cpu = make_apple_silicon_cpu(4, 0, 6);
            if let Some(tiers) = &mut cpu.apple_silicon_info {
                tiers.s_core_count = u32::MAX;
            }
            let memory = crate::device::MemoryInfo {
                total_bytes: u64::MAX,
                used_bytes: u64::MAX,
                buffers_bytes: u64::MAX,
                cached_bytes: u64::MAX,
                index: 0,
                host_id: String::new(),
                hostname: String::new(),
                instance: String::new(),
                available_bytes: 0,
                free_bytes: 0,
                swap_total_bytes: 0,
                swap_used_bytes: 0,
                swap_free_bytes: 0,
                utilization: 100.0,
                time: String::new(),
            };
            state.cpu_info = vec![cpu.clone(), cpu];
            state.memory_info = vec![memory.clone(), memory.clone()];

            // 2^64 bytes is 16777216 TB.
            let rendered = strip_ansi(&render_system_view(&state));
            assert_eq!(rendered.matches("16777216.00T").count(), 4, "{rendered}");
            assert_eq!(cpu_cores_cell(&state), "8589934590");

            for cols in [30, 80, 200] {
                let mut buf = BufferWriter::new();
                crate::ui::local_header::draw_local_header_bar(&mut buf, &state, cols);
            }
            let mut buf = BufferWriter::new();
            // The second row has parts but a total of zero.
            let no_total = crate::device::MemoryInfo {
                total_bytes: 0,
                used_bytes: 3,
                buffers_bytes: 1,
                cached_bytes: 1,
                ..memory.clone()
            };
            for row in [&memory, &no_total] {
                crate::ui::renderers::memory_renderer::print_memory_info(
                    &mut buf, 0, row, 80, 0, true,
                );
            }
        }
    }

    fn make_local_state() -> AppState {
        let mut state = AppState::new();
        state.is_local_mode = true;
        state
    }

    fn make_remote_state(node_count: usize) -> AppState {
        let mut state = AppState::new();
        state.is_local_mode = false;
        state.tabs = vec!["All".to_string()];
        for i in 0..node_count {
            let host = format!("host-{i}");
            state.tabs.push(host.clone());
            let mut cs = ConnectionStatus::new(host.clone(), format!("http://{host}:9090"));
            cs.mark_success();
            state.connection_status.insert(host.clone(), cs);
            state.gpu_info.push(GpuInfo {
                uuid: format!("gpu-{i}"),
                time: String::new(),
                name: "Test GPU".to_string(),
                device_type: "GPU".to_string(),
                host_id: host.clone(),
                hostname: host.clone(),
                instance: host,
                utilization: (i as f64 * 10.0) % 100.0,
                ane_utilization: 0.0,
                dla_utilization: None,
                tensorcore_utilization: None,
                temperature: 60,
                used_memory: 2048,
                total_memory: 8192,
                frequency: 1500,
                power_consumption: 200.0,
                gpu_core_count: None,
                temperature_threshold_slowdown: None,
                temperature_threshold_shutdown: None,
                temperature_threshold_max_operating: None,
                temperature_threshold_acoustic: None,
                performance_state: None,
                fan_speed_rpm: None,
                numa_node_id: None,
                gsp_firmware_mode: None,
                gsp_firmware_version: None,
                nvlink_remote_devices: Vec::new(),
                gpm_metrics: None,
                detail: HashMap::new(),
            });
        }
        state.current_tab = 0;
        state
    }

    #[test]
    fn test_draw_system_view_local_does_not_panic() {
        let state = make_local_state();
        let mut buf: Vec<u8> = Vec::new();
        draw_system_view(&mut buf, &state, 160);
        assert!(!buf.is_empty());
    }

    #[test]
    fn test_draw_system_view_remote_does_not_panic() {
        let state = make_remote_state(8);
        let mut buf: Vec<u8> = Vec::new();
        draw_system_view(&mut buf, &state, 160);
        assert!(!buf.is_empty());
    }

    #[test]
    fn test_draw_system_view_remote_narrow_terminal() {
        // Narrow terminal: grid_width will be zero or negative — no panic.
        let state = make_remote_state(4);
        let mut buf: Vec<u8> = Vec::new();
        draw_system_view(&mut buf, &state, 80);
        assert!(!buf.is_empty());
    }

    fn render_system_view(state: &AppState) -> String {
        let mut buf: Vec<u8> = Vec::new();
        draw_system_view(&mut buf, state, 80);
        String::from_utf8_lossy(&buf).into_owned()
    }

    /// Issue #418: Avg. Power divides by the devices that reported power. An
    /// ATOM Max card reports on one die of four; dividing by every device
    /// showed a quarter of the per-card draw.
    #[test]
    fn avg_power_is_over_reporting_devices() {
        let mut state = make_remote_state(4);
        for gpu in state.gpu_info.iter_mut().skip(1).step_by(2) {
            gpu.power_consumption = crate::device::types::GPU_METRIC_UNAVAILABLE;
        }
        let rendered = render_system_view(&state);
        assert!(rendered.contains("200.0W"), "{rendered}");
        assert!(!rendered.contains("100.0W"), "{rendered}");
    }

    /// Issue #549: locally on Apple Silicon the total is the package's or
    /// nothing. Remote rows never carry it, so a cluster shows GPU power.
    #[test]
    fn total_power_is_na_when_the_package_has_no_reading() {
        use crate::metrics::gpu_readings::tests::apple;

        let mut state = make_local_state();
        state.gpu_info = vec![apple(None)];
        let rendered = render_system_view(&state);
        assert!(!rendered.contains("0.0kW"), "{rendered}");
        state.gpu_info = vec![apple(Some("212500"))];
        assert!(render_system_view(&state).contains("0.2kW"));

        let mut state = make_remote_state(1);
        state.gpu_info = vec![apple(None)];
        assert!(render_system_view(&state).contains("0.0kW"));
    }

    /// With no device reporting power, the average is N/A rather than 0 W,
    /// the way GPU Util already renders.
    #[test]
    fn avg_power_is_na_when_nothing_reported() {
        let mut state = make_remote_state(2);
        for gpu in &mut state.gpu_info {
            gpu.power_consumption = crate::device::types::GPU_METRIC_UNAVAILABLE;
        }
        let rendered = render_system_view(&state);
        assert!(rendered.contains("N/A"), "{rendered}");
        assert!(!rendered.contains("0.0W"), "{rendered}");
    }

    #[test]
    fn test_draw_dashboard_items_does_not_panic() {
        let state = make_remote_state(2);
        let mut buf: Vec<u8> = Vec::new();
        draw_dashboard_items(&mut buf, &state, 160);
        // Should at least write the separator
        assert!(!buf.is_empty());
    }
}
