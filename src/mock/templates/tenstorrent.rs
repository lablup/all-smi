//! Tenstorrent NPU mock template generator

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

use crate::mock::constants::DEFAULT_TENSTORRENT_NAME;
use crate::mock::metrics::GpuMetrics;
use all_smi::traits::mock_generator::{
    MockConfig, MockData, MockGenerator, MockPlatform, MockResult,
};
use rand::{RngExt, rng};

/// Board type luwen decodes for a Wormhole n300 (`0x14` in bits 36..56 of
/// the board serial).
const BOARD_TYPE: &str = "n300";
/// Board-type code luwen's `try_board_type` maps to `n300`.
const BOARD_TYPE_CODE: u64 = 0x14;

/// `total_memory` the reader's `determine_memory_and_tdp` assigns to an
/// `n300` board, in bytes.
const READER_TOTAL_MEMORY_BYTES: u64 = 96 * 1024 * 1024 * 1024;
/// TDP the reader's `determine_memory_and_tdp` assigns to an `n300` board;
/// `estimate_utilization` divides the measured power by it.
const READER_TDP_WATTS: f64 = 300.0;
/// Ceiling `estimate_utilization` assumes for the AI clock.
const READER_MAX_AICLK_MHZ: f64 = 1200.0;

/// Board TDP limit in the upper half of the telemetry `tdp` register
/// (`docs/Devlog-Tenstorrent.md` lists 160 W for `n300`).
const TDP_LIMIT_WATTS: u32 = 160;
/// TDC limit in the upper half of the telemetry `tdc` register. Not
/// documented in the repository; chosen above the mock's peak current.
const TDC_LIMIT_AMPS: u32 = 200;
/// Raw `thm_limits` register, as in the reader's telemetry tests.
const THERMAL_LIMIT: u32 = 90;

/// PCI IDs the reader writes for a Wormhole card.
const PCIE_VENDOR_ID: &str = "0x1e52";
const PCIE_DEVICE_ID: &str = "0x401e";

/// ARC firmware register for release 2.25.0.0, the release luwen's
/// Wormhole telemetry code names. The reader prints it with luwen's
/// `arc_fw_version`, which reads bits 16..24 as the major number, so a real
/// host shows the minor and patch parts as `25.0.0`.
const ARC_FW_REGISTER: u32 = 0x0219_0000;
const ETH_FW_VERSION: &str = "6.9.0";
const SPIBOOTROM_FW_VERSION: &str = "1.0.0";
const FW_DATE: &str = "2026-08-01";

/// Status registers as `0x` plus eight hex digits, the shape
/// `CommonNpuExporter::parse_hex_register` accepts. A healthy card has no
/// faults and no throttling.
const FAULTS: &str = "0x00000000";
const THROTTLER: &str = "0x00000000";
const DDR_STATUS: &str = "0x00001234";
const PCIE_STATUS: &str = "0x00000007";
const ETH_STATUS: [&str; 2] = ["0x00000011", "0x00000022"];

/// Tenstorrent NPU mock generator.
///
/// The exposition mirrors what a real Wormhole n300 host serves from
/// `src/api/metrics/gpu.rs` plus `src/api/metrics/npu/tenstorrent.rs` with
/// the luwen reader behind them: the generic `all_smi_gpu_*` series with the
/// host as `instance` (memory used is always 0, the reader does not track
/// it), `all_smi_ane_utilization` at 0, `all_smi_gpu_info` carrying the
/// reader's non-volatile detail keys, and the `all_smi_tenstorrent_*`
/// family. Wormhole telemetry has no DDR firmware version and no DRAM speed,
/// so `all_smi_tenstorrent_ddr_firmware_info` and
/// `all_smi_tenstorrent_dram_info` are absent, and `fan_rpm` reads 0.
///
/// The derived values keep the reader's invariants: card utilization is
/// `estimate_utilization` of the power and AI clock, the card temperature is
/// the ASIC temperature, the card frequency is the AI clock, the power and
/// current are the low halves of the raw `tdp_limit` and `tdc_limit`
/// registers, and the heartbeat equals the ARC0 health counter.
pub struct TenstorrentMockGenerator {
    gpu_name: String,
    instance_name: String,
}

/// One device's telemetry for a single render.
struct Telemetry {
    power_w: u32,
    aiclk_mhz: u32,
    vcore_mv: u32,
    current_a: u32,
    asic_c: u32,
    vreg_c: u32,
    inlet_c: u32,
    fan_pct: u32,
    arc0_health: u64,
    arc3_health: u64,
}

impl Telemetry {
    /// Readings around the load `gpu.utilization` describes: an idle card
    /// sits near 500 MHz and 25 W, a saturated one near 1000 MHz and
    /// 145 W, below the board's 160 W TDP limit.
    fn sample(i: usize, gpu: &GpuMetrics, now_secs: u64, rng: &mut impl RngExt) -> Self {
        let load = f64::from(gpu.utilization.clamp(0.0, 100.0)) / 100.0;
        let power_w = (25.0 + load * 120.0 + rng.random_range(-2.0..2.0)).round() as u32;
        let aiclk_mhz = (500.0 + load * 500.0).round() as u32;
        let vcore_mv = (750.0 + load * 100.0).round() as u32;
        let current_a = (f64::from(power_w) * 0.8 / (f64::from(vcore_mv) / 1000.0)).round() as u32;
        let asic_c = (40.0 + load * 35.0 + rng.random_range(-1.0..1.0)).round() as u32;
        let vreg_c = asic_c + rng.random_range(0..4);
        let inlet_c = (30.0 + load * 8.0).round() as u32;
        let fan_pct = (30.0 + load * 50.0).round() as u32;
        // ARC health counters advance once per second while the firmware
        // runs; the offset keeps the cards apart.
        let arc0_health = now_secs + i as u64 * 1000;
        let arc3_health = now_secs / 2 + i as u64 * 1000;
        Self {
            power_w,
            aiclk_mhz,
            vcore_mv,
            current_a,
            asic_c,
            vreg_c,
            inlet_c,
            fan_pct,
            arc0_health,
            arc3_health,
        }
    }

    /// `estimate_utilization` from the reader: 60 % power share of the
    /// reader's TDP, 30 % clock share of 1200 MHz, plus 10 points while the
    /// heartbeat is non-zero.
    fn utilization(&self) -> f64 {
        let power = (f64::from(self.power_w) / READER_TDP_WATTS * 100.0).min(100.0);
        let clock = (f64::from(self.aiclk_mhz) / READER_MAX_AICLK_MHZ * 100.0).min(100.0);
        let heartbeat = if self.arc0_health > 0 { 1.0 } else { 0.0 };
        let util = (power * 0.6 + clock * 0.3 + heartbeat * 10.0).min(100.0);
        (util * 100.0).round() / 100.0
    }

    /// Raw `tdp` register: limit in the upper half, power in the lower.
    fn tdp_register(&self) -> u32 {
        (TDP_LIMIT_WATTS << 16) | (self.power_w & 0xFFFF)
    }

    /// Raw `tdc` register: limit in the upper half, current in the lower.
    fn tdc_register(&self) -> u32 {
        (TDC_LIMIT_AMPS << 16) | (self.current_a & 0xFFFF)
    }
}

/// `MAJOR.MINOR.PATCH` exactly as luwen's `arc_fw_version` decodes it.
fn arc_fw_version() -> String {
    format!(
        "{}.{}.{}",
        (ARC_FW_REGISTER >> 16) & 0xFF,
        (ARC_FW_REGISTER >> 8) & 0xFF,
        ARC_FW_REGISTER & 0xFF
    )
}

/// The board serial luwen reads, as `board_serial_number_hex` prints it.
/// The board-type code sits in bits 36 and up; the low 32 bits come from
/// the mock device's uuid so each card keeps a stable, distinct serial.
fn board_id(i: usize, gpu: &GpuMetrics) -> String {
    let hex: String = gpu
        .uuid
        .chars()
        .filter(char::is_ascii_hexdigit)
        .take(8)
        .collect();
    let low = u32::from_str_radix(&hex, 16).unwrap_or(i as u32);
    format!("{:016x}", (BOARD_TYPE_CODE << 36) | u64::from(low))
}

fn pcie_address(i: usize) -> String {
    format!("0000:{:02x}:00.0", 0x03 + i)
}

impl TenstorrentMockGenerator {
    pub fn new(gpu_name: Option<String>, instance_name: String) -> Self {
        Self {
            gpu_name: gpu_name.unwrap_or_else(|| DEFAULT_TENSTORRENT_NAME.to_string()),
            instance_name,
        }
    }

    pub fn build_tenstorrent_template(&self, gpus: &[GpuMetrics]) -> String {
        let mut template = String::with_capacity(32 * 1024);

        self.add_gpu_metrics(&mut template, gpus);
        self.add_ane_utilization(&mut template, gpus);
        self.add_gpu_info_metric(&mut template, gpus);
        self.add_firmware_metrics(&mut template, gpus);
        self.add_temperature_metrics(&mut template, gpus);
        self.add_clock_metrics(&mut template, gpus);
        self.add_power_metrics(&mut template, gpus);
        self.add_status_metrics(&mut template, gpus);
        self.add_board_metrics(&mut template, gpus);
        self.add_pcie_metrics(&mut template, gpus);

        super::common::add_system_metrics(&mut template, &self.instance_name);

        template
    }

    /// GPU-family base labels. `gpu_uuid` is the board serial, which is the
    /// uuid the reader reports.
    fn gpu_labels(&self, i: usize, gpu: &GpuMetrics) -> String {
        format!(
            "gpu=\"{}\", instance=\"{}\", gpu_uuid=\"{}\", gpu_index=\"{i}\"",
            self.gpu_name,
            self.instance_name,
            board_id(i, gpu)
        )
    }

    /// NPU base labels used by the Tenstorrent vendor series.
    fn npu_labels(&self, i: usize, gpu: &GpuMetrics) -> String {
        format!(
            "npu=\"{}\", instance=\"{}\", npu_uuid=\"{}\", npu_index=\"{i}\"",
            self.gpu_name,
            self.instance_name,
            board_id(i, gpu)
        )
    }

    fn push_header(template: &mut String, name: &str, help: &str, kind: &str) {
        template.push_str(&format!("# HELP {name} {help}\n# TYPE {name} {kind}\n"));
    }

    /// One `npu`-labelled row per device for `name`, with `value(i)` as the
    /// sample (a literal or a placeholder) and `extra` labels appended.
    fn push_npu_family(
        &self,
        template: &mut String,
        gpus: &[GpuMetrics],
        (name, help, kind): (&str, &str, &str),
        extra: impl Fn(usize) -> String,
        value: impl Fn(usize) -> String,
    ) {
        Self::push_header(template, name, help, kind);
        for (i, gpu) in gpus.iter().enumerate() {
            let labels = self.npu_labels(i, gpu);
            let extra = extra(i);
            let sep = if extra.is_empty() { "" } else { ", " };
            template.push_str(&format!("{name}{{{labels}{sep}{extra}}} {}\n", value(i)));
        }
    }

    fn add_gpu_metrics(&self, template: &mut String, gpus: &[GpuMetrics]) {
        let families = [
            (
                "all_smi_gpu_utilization",
                "GPU utilization percentage (omitted when the device reports no utilization)",
                "TT_UTIL",
            ),
            (
                "all_smi_gpu_memory_used_bytes",
                "GPU memory used in bytes",
                "",
            ),
            (
                "all_smi_gpu_memory_total_bytes",
                "GPU memory total in bytes",
                "",
            ),
            (
                "all_smi_gpu_temperature_celsius",
                "GPU temperature in celsius (omitted when no sensor reports one)",
                "TT_ASIC",
            ),
            (
                "all_smi_gpu_power_consumption_watts",
                "GPU power consumption in watts (omitted when the device reports no power)",
                "TT_POWER",
            ),
            (
                "all_smi_gpu_frequency_mhz",
                "GPU frequency in MHz (omitted when the device exposes no clock probe)",
                "TT_AICLK",
            ),
        ];
        for (name, help, key) in families {
            Self::push_header(template, name, help, "gauge");
            for (i, gpu) in gpus.iter().enumerate() {
                let labels = self.gpu_labels(i, gpu);
                let value = match name {
                    // The reader leaves memory tracking as a TODO.
                    "all_smi_gpu_memory_used_bytes" => "0".to_string(),
                    "all_smi_gpu_memory_total_bytes" => READER_TOTAL_MEMORY_BYTES.to_string(),
                    _ => format!("{{{{{key}_{i}}}}}"),
                };
                template.push_str(&format!("{name}{{{labels}}} {value}\n"));
            }
        }
    }

    fn add_ane_utilization(&self, template: &mut String, gpus: &[GpuMetrics]) {
        Self::push_header(
            template,
            "all_smi_ane_utilization",
            "ANE utilization in mW (omitted when the native metrics source is unavailable)",
            "gauge",
        );
        for (i, gpu) in gpus.iter().enumerate() {
            let labels = self.gpu_labels(i, gpu);
            template.push_str(&format!("all_smi_ane_utilization{{{labels}}} 0\n"));
        }
    }

    /// `all_smi_gpu_info` with `type="NPU"` and the detail keys the luwen
    /// reader writes for a Wormhole card, minus the volatile telemetry keys,
    /// sorted as the exporter sorts them. `tdp_limit` and `tdc_limit` hold
    /// the raw registers and move with the power and current readings.
    fn add_gpu_info_metric(&self, template: &mut String, gpus: &[GpuMetrics]) {
        Self::push_header(
            template,
            "all_smi_gpu_info",
            "GPU/NPU device information",
            "gauge",
        );
        for (i, gpu) in gpus.iter().enumerate() {
            let base = self.gpu_labels(i, gpu);
            let detail = device_detail(i, gpu)
                .iter()
                .map(|(k, v)| format!("{k}=\"{v}\""))
                .collect::<Vec<_>>()
                .join(", ");
            template.push_str(&format!(
                "all_smi_gpu_info{{{base}, type=\"NPU\", {detail}}} 1\n"
            ));
        }
    }

    fn add_firmware_metrics(&self, template: &mut String, gpus: &[GpuMetrics]) {
        let arc = arc_fw_version();
        let one = |_: usize| "1".to_string();
        self.push_npu_family(
            template,
            gpus,
            (
                "all_smi_tenstorrent_arc_firmware_info",
                "ARC firmware version",
                "gauge",
            ),
            |_| format!("version=\"{arc}\""),
            one,
        );
        self.push_npu_family(
            template,
            gpus,
            (
                "all_smi_tenstorrent_eth_firmware_info",
                "Ethernet firmware version",
                "gauge",
            ),
            |_| format!("version=\"{ETH_FW_VERSION}\""),
            one,
        );
        self.push_npu_family(
            template,
            gpus,
            (
                "all_smi_tenstorrent_firmware_date_info",
                "Firmware build date",
                "gauge",
            ),
            |_| format!("date=\"{FW_DATE}\""),
            one,
        );
        self.push_npu_family(
            template,
            gpus,
            (
                "all_smi_tenstorrent_spibootrom_firmware_info",
                "SPI Boot ROM firmware version",
                "gauge",
            ),
            |_| format!("version=\"{SPIBOOTROM_FW_VERSION}\""),
            one,
        );
    }

    fn add_temperature_metrics(&self, template: &mut String, gpus: &[GpuMetrics]) {
        for (name, help, key) in [
            (
                "all_smi_tenstorrent_asic_temperature_celsius",
                "ASIC temperature in celsius",
                "TT_ASIC",
            ),
            (
                "all_smi_tenstorrent_vreg_temperature_celsius",
                "Voltage regulator temperature in celsius",
                "TT_VREG",
            ),
            (
                "all_smi_tenstorrent_inlet_temperature_celsius",
                "Inlet temperature in celsius",
                "TT_INLET",
            ),
        ] {
            self.push_npu_family(
                template,
                gpus,
                (name, help, "gauge"),
                |_| String::new(),
                |i| format!("{{{{{key}_{i}}}}}"),
            );
        }
    }

    fn add_clock_metrics(&self, template: &mut String, gpus: &[GpuMetrics]) {
        self.push_npu_family(
            template,
            gpus,
            (
                "all_smi_tenstorrent_aiclk_mhz",
                "AI clock frequency in MHz",
                "gauge",
            ),
            |_| String::new(),
            |i| format!("{{{{TT_AICLK_{i}}}}}"),
        );
        // AXI and ARC clocks are fixed domains; the values are the ones in
        // the reader's telemetry tests.
        self.push_npu_family(
            template,
            gpus,
            (
                "all_smi_tenstorrent_axiclk_mhz",
                "AXI clock frequency in MHz",
                "gauge",
            ),
            |_| String::new(),
            |_| "900".to_string(),
        );
        self.push_npu_family(
            template,
            gpus,
            (
                "all_smi_tenstorrent_arcclk_mhz",
                "ARC clock frequency in MHz",
                "gauge",
            ),
            |_| String::new(),
            |_| "540".to_string(),
        );
    }

    fn add_power_metrics(&self, template: &mut String, gpus: &[GpuMetrics]) {
        for (name, help, kind, key) in [
            (
                "all_smi_tenstorrent_voltage_volts",
                "Core voltage in volts",
                "gauge",
                "TT_VOLT",
            ),
            (
                "all_smi_tenstorrent_current_amperes",
                "Current in amperes",
                "gauge",
                "TT_CURRENT",
            ),
            (
                "all_smi_tenstorrent_tdp_limit_watts",
                "TDP limit in watts",
                "gauge",
                "TT_TDP_RAW",
            ),
            (
                "all_smi_tenstorrent_tdc_limit_amperes",
                "TDC limit in amperes",
                "gauge",
                "TT_TDC_RAW",
            ),
        ] {
            self.push_npu_family(
                template,
                gpus,
                (name, help, kind),
                |_| String::new(),
                |i| format!("{{{{{key}_{i}}}}}"),
            );
        }
        self.push_npu_family(
            template,
            gpus,
            (
                "all_smi_tenstorrent_thermal_limit_celsius",
                "Thermal limit in celsius",
                "gauge",
            ),
            |_| String::new(),
            |_| THERMAL_LIMIT.to_string(),
        );
        self.push_npu_family(
            template,
            gpus,
            (
                "all_smi_tenstorrent_heartbeat",
                "Device heartbeat counter",
                "counter",
            ),
            |_| String::new(),
            |i| format!("{{{{TT_ARC0_{i}}}}}"),
        );
    }

    fn add_status_metrics(&self, template: &mut String, gpus: &[GpuMetrics]) {
        let one = |_: usize| "1".to_string();
        self.push_npu_family(
            template,
            gpus,
            (
                "all_smi_tenstorrent_pcie_status_info",
                "PCIe status register value",
                "gauge",
            ),
            |_| format!("status=\"{PCIE_STATUS}\""),
            one,
        );

        // Two rows per device, port 0 then port 1, as the exporter emits.
        Self::push_header(
            template,
            "all_smi_tenstorrent_eth_status_info",
            "Ethernet status register value",
            "gauge",
        );
        for (i, gpu) in gpus.iter().enumerate() {
            let labels = self.npu_labels(i, gpu);
            for (port, status) in ETH_STATUS.iter().enumerate() {
                template.push_str(&format!(
                    "all_smi_tenstorrent_eth_status_info{{{labels}, port=\"{port}\", status=\"{status}\"}} 1\n"
                ));
            }
        }

        let hex = |register: &str| {
            u32::from_str_radix(register.trim_start_matches("0x"), 16)
                .unwrap_or(0)
                .to_string()
        };
        let ddr = hex(DDR_STATUS);
        self.push_npu_family(
            template,
            gpus,
            (
                "all_smi_tenstorrent_ddr_status",
                "DDR status register value",
                "gauge",
            ),
            |_| String::new(),
            |_| ddr.clone(),
        );
        self.push_npu_family(
            template,
            gpus,
            (
                "all_smi_tenstorrent_arc0_health",
                "ARC0 health counter",
                "counter",
            ),
            |_| String::new(),
            |i| format!("{{{{TT_ARC0_{i}}}}}"),
        );
        self.push_npu_family(
            template,
            gpus,
            (
                "all_smi_tenstorrent_arc3_health",
                "ARC3 health counter",
                "counter",
            ),
            |_| String::new(),
            |i| format!("{{{{TT_ARC3_{i}}}}}"),
        );
        let faults = hex(FAULTS);
        self.push_npu_family(
            template,
            gpus,
            (
                "all_smi_tenstorrent_faults",
                "Fault register value",
                "gauge",
            ),
            |_| String::new(),
            |_| faults.clone(),
        );
        let throttler = hex(THROTTLER);
        self.push_npu_family(
            template,
            gpus,
            (
                "all_smi_tenstorrent_throttler",
                "Throttler state register value",
                "gauge",
            ),
            |_| String::new(),
            |_| throttler.clone(),
        );
        self.push_npu_family(
            template,
            gpus,
            (
                "all_smi_tenstorrent_fan_speed_percent",
                "Fan speed percentage",
                "gauge",
            ),
            |_| String::new(),
            |i| format!("{{{{TT_FAN_{i}}}}}"),
        );
        // Wormhole telemetry never fills `fan_rpm`; the reader still
        // writes the key, so the series is present at 0.
        self.push_npu_family(
            template,
            gpus,
            ("all_smi_tenstorrent_fan_rpm", "Fan speed in RPM", "gauge"),
            |_| String::new(),
            |_| "0".to_string(),
        );
    }

    fn add_board_metrics(&self, template: &mut String, gpus: &[GpuMetrics]) {
        Self::push_header(
            template,
            "all_smi_tenstorrent_board_info",
            "Tenstorrent board information",
            "gauge",
        );
        let arch = board_architecture(&self.gpu_name);
        for (i, gpu) in gpus.iter().enumerate() {
            let labels = self.npu_labels(i, gpu);
            template.push_str(&format!(
                "all_smi_tenstorrent_board_info{{{labels}, board_type=\"{BOARD_TYPE}\", board_id=\"{}\", architecture=\"{arch}\"}} 1\n",
                board_id(i, gpu)
            ));
        }
    }

    fn add_pcie_metrics(&self, template: &mut String, gpus: &[GpuMetrics]) {
        self.push_npu_family(
            template,
            gpus,
            (
                "all_smi_tenstorrent_pcie_address_info",
                "PCIe address information",
                "gauge",
            ),
            |i| format!("address=\"{}\"", pcie_address(i)),
            |_| "1".to_string(),
        );
        self.push_npu_family(
            template,
            gpus,
            (
                "all_smi_tenstorrent_pcie_device_info",
                "PCIe device identification",
                "gauge",
            ),
            |_| format!("vendor_id=\"{PCIE_VENDOR_ID}\", device_id=\"{PCIE_DEVICE_ID}\""),
            |_| "1".to_string(),
        );
        self.push_npu_family(
            template,
            gpus,
            (
                "all_smi_tenstorrent_pcie_generation",
                "PCIe generation",
                "gauge",
            ),
            |_| String::new(),
            |_| "4".to_string(),
        );
        self.push_npu_family(
            template,
            gpus,
            ("all_smi_tenstorrent_pcie_width", "PCIe link width", "gauge"),
            |_| String::new(),
            |_| "16".to_string(),
        );
    }

    pub fn render_tenstorrent_response(&self, template: &str, gpus: &[GpuMetrics]) -> String {
        let mut response = template.to_string();
        let mut rng = rng();
        let now_secs = u64::try_from(chrono::Utc::now().timestamp()).unwrap_or(0);

        for (i, gpu) in gpus.iter().enumerate() {
            let t = Telemetry::sample(i, gpu, now_secs, &mut rng);
            let values = [
                ("TT_UTIL", format!("{}", t.utilization())),
                ("TT_ASIC", t.asic_c.to_string()),
                ("TT_VREG", t.vreg_c.to_string()),
                ("TT_INLET", t.inlet_c.to_string()),
                ("TT_POWER", t.power_w.to_string()),
                ("TT_AICLK", t.aiclk_mhz.to_string()),
                ("TT_VOLT", format!("{}", f64::from(t.vcore_mv) / 1000.0)),
                ("TT_CURRENT", t.current_a.to_string()),
                ("TT_TDP_RAW", t.tdp_register().to_string()),
                ("TT_TDC_RAW", t.tdc_register().to_string()),
                ("TT_ARC0", t.arc0_health.to_string()),
                ("TT_ARC3", t.arc3_health.to_string()),
                ("TT_FAN", t.fan_pct.to_string()),
            ];
            for (key, value) in values {
                response = response.replace(&format!("{{{{{key}_{i}}}}}"), &value);
            }
        }

        super::common::render_system_metrics(response)
    }
}

/// The `architecture` label the exporter derives from the device name.
fn board_architecture(name: &str) -> &'static str {
    if name.contains("Grayskull") {
        "grayskull"
    } else if name.contains("Wormhole") {
        "wormhole"
    } else if name.contains("Blackhole") {
        "blackhole"
    } else {
        "unknown"
    }
}

/// The non-volatile detail keys the luwen reader writes for a Wormhole
/// card, in label-name order. Wormhole leaves `ddr_fw_version` at 0 and
/// `ddr_speed` unset, so neither `ddr_fw_version` nor `dram_speed` appears.
fn device_detail(i: usize, gpu: &GpuMetrics) -> Vec<(&'static str, String)> {
    let arc = arc_fw_version();
    let address = pcie_address(i);
    vec![
        ("arc_fw_version", arc.clone()),
        ("board_id", board_id(i, gpu)),
        ("board_type", BOARD_TYPE.to_string()),
        ("eth_fw_version", ETH_FW_VERSION.to_string()),
        ("fw_date", FW_DATE.to_string()),
        ("lib_name", "Luwen".to_string()),
        ("lib_version", arc),
        ("pci_bus_id", address.clone()),
        ("pcie_address", address),
        ("pcie_device_id", PCIE_DEVICE_ID.to_string()),
        ("pcie_link_gen", "4".to_string()),
        ("pcie_link_width", "16".to_string()),
        ("pcie_vendor_id", PCIE_VENDOR_ID.to_string()),
        ("spibootrom_fw_version", SPIBOOTROM_FW_VERSION.to_string()),
        ("tdc_limit", format!("{{{{TT_TDC_RAW_{i}}}}}")),
        ("tdp_limit", format!("{{{{TT_TDP_RAW_{i}}}}}")),
        ("thermal_limit", THERMAL_LIMIT.to_string()),
    ]
}

impl MockGenerator for TenstorrentMockGenerator {
    fn generate(&self, config: &MockConfig) -> MockResult<MockData> {
        self.validate_config(config)?;

        let gpus =
            super::common::generate_gpu_metrics(config.device_count, READER_TOTAL_MEMORY_BYTES);
        let template = self.build_tenstorrent_template(&gpus);
        let response = self.render_tenstorrent_response(&template, &gpus);

        Ok(MockData {
            response,
            content_type: "text/plain; version=0.0.4".to_string(),
            timestamp: chrono::Utc::now(),
            platform: MockPlatform::Custom("Tenstorrent".to_string()),
        })
    }

    fn generate_template(&self, config: &MockConfig) -> MockResult<String> {
        self.validate_config(config)?;
        let gpus = super::common::generate_empty_gpu_metrics(
            config.device_count,
            READER_TOTAL_MEMORY_BYTES,
        );
        Ok(self.build_tenstorrent_template(&gpus))
    }

    fn render(&self, template: &str, _config: &MockConfig) -> MockResult<String> {
        Ok(template.to_string())
    }

    fn platform(&self) -> MockPlatform {
        MockPlatform::Custom("Tenstorrent".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::metrics::PlatformType;
    use crate::mock::node::MockNode;

    fn value(line: &str) -> f64 {
        line.rsplit(' ').next().unwrap().parse().unwrap()
    }

    fn sample(out: &str, family: &str, index: usize) -> f64 {
        let prefix = format!("{family}{{");
        out.lines()
            .find(|l| {
                l.starts_with(&prefix)
                    && (l.contains(&format!("gpu_index=\"{index}\""))
                        || l.contains(&format!("npu_index=\"{index}\"")))
            })
            .map(value)
            .unwrap_or_else(|| panic!("missing {family} for {index}"))
    }

    /// The exposition the mock server serves, through the node path.
    fn served() -> String {
        let mut node = MockNode::new(
            "node-0001".to_string(),
            DEFAULT_TENSTORRENT_NAME.to_string(),
            PlatformType::Tenstorrent,
        );
        node.update();
        node.get_response().to_string()
    }

    #[test]
    fn tenstorrent_mock_emits_the_real_exporter_series() {
        let out = served();
        assert!(!out.contains("{{"), "unfilled placeholder:\n{out}");
        for name in [
            "all_smi_gpu_utilization{",
            "all_smi_gpu_memory_used_bytes{",
            "all_smi_gpu_memory_total_bytes{",
            "all_smi_gpu_temperature_celsius{",
            "all_smi_gpu_power_consumption_watts{",
            "all_smi_gpu_frequency_mhz{",
            "all_smi_ane_utilization{",
            "all_smi_gpu_info{",
            "all_smi_tenstorrent_arc_firmware_info{",
            "all_smi_tenstorrent_eth_firmware_info{",
            "all_smi_tenstorrent_firmware_date_info{",
            "all_smi_tenstorrent_spibootrom_firmware_info{",
            "all_smi_tenstorrent_asic_temperature_celsius{",
            "all_smi_tenstorrent_vreg_temperature_celsius{",
            "all_smi_tenstorrent_inlet_temperature_celsius{",
            "all_smi_tenstorrent_aiclk_mhz{",
            "all_smi_tenstorrent_axiclk_mhz{",
            "all_smi_tenstorrent_arcclk_mhz{",
            "all_smi_tenstorrent_voltage_volts{",
            "all_smi_tenstorrent_current_amperes{",
            "all_smi_tenstorrent_tdp_limit_watts{",
            "all_smi_tenstorrent_tdc_limit_amperes{",
            "all_smi_tenstorrent_thermal_limit_celsius{",
            "all_smi_tenstorrent_heartbeat{",
            "all_smi_tenstorrent_pcie_status_info{",
            "all_smi_tenstorrent_eth_status_info{",
            "all_smi_tenstorrent_ddr_status{",
            "all_smi_tenstorrent_arc0_health{",
            "all_smi_tenstorrent_arc3_health{",
            "all_smi_tenstorrent_faults{",
            "all_smi_tenstorrent_throttler{",
            "all_smi_tenstorrent_fan_speed_percent{",
            "all_smi_tenstorrent_fan_rpm{",
            "all_smi_tenstorrent_board_info{",
            "all_smi_tenstorrent_pcie_address_info{",
            "all_smi_tenstorrent_pcie_device_info{",
            "all_smi_tenstorrent_pcie_generation{",
            "all_smi_tenstorrent_pcie_width{",
        ] {
            assert!(out.contains(name), "missing {name}");
        }
        for name in [
            "all_smi_npu_soc_utilization",
            "all_smi_temperature_",
            "all_smi_aiclk_mhz",
            "all_smi_axiclk_mhz",
            "all_smi_arcclk_mhz",
            "all_smi_voltage_volts",
            "all_smi_current_amperes",
            "all_smi_tenstorrent_driver_version",
            "all_smi_tenstorrent_ddr_firmware_info",
            "all_smi_tenstorrent_dram_info",
            "all_smi_ane_power_watts",
            "all_smi_gpu_fan_speed_rpm",
        ] {
            assert!(!out.contains(name), "unexpected {name}");
        }
        assert!(out.contains("gpu=\"Tenstorrent Wormhole n300\", instance=\"node-0001\""));
        assert!(!out.contains("Grayskull"));
        assert!(out.contains("architecture=\"wormhole\""));
    }

    /// `all_smi_gpu_info` carries exactly the reader's non-volatile keys,
    /// sorted, and none of the volatile telemetry keys.
    #[test]
    fn tenstorrent_mock_gpu_info_labels_match_the_reader() {
        let out = served();
        let info = out
            .lines()
            .find(|l| l.starts_with("all_smi_gpu_info{"))
            .unwrap();
        let keys: Vec<&str> = info
            .split(", ")
            .filter_map(|pair| pair.split_once('=').map(|(k, _)| k))
            .skip_while(|k| *k != "type")
            .skip(1)
            .collect();
        let mut sorted = keys.clone();
        sorted.sort_unstable();
        assert_eq!(keys, sorted, "{info}");
        assert_eq!(
            keys,
            [
                "arc_fw_version",
                "board_id",
                "board_type",
                "eth_fw_version",
                "fw_date",
                "lib_name",
                "lib_version",
                "pci_bus_id",
                "pcie_address",
                "pcie_device_id",
                "pcie_link_gen",
                "pcie_link_width",
                "pcie_vendor_id",
                "spibootrom_fw_version",
                "tdc_limit",
                "tdp_limit",
                "thermal_limit",
            ]
        );
        assert!(info.contains("lib_name=\"Luwen\", lib_version=\"25.0.0\""));
    }

    /// The reader's derived values hold on every card.
    #[test]
    fn tenstorrent_mock_keeps_the_reader_invariants() {
        let out = served();
        for i in 0..crate::mock::constants::NUM_GPUS {
            let power = sample(&out, "all_smi_gpu_power_consumption_watts", i);
            let aiclk = sample(&out, "all_smi_tenstorrent_aiclk_mhz", i);
            let util = sample(&out, "all_smi_gpu_utilization", i);
            let expected = ((power / READER_TDP_WATTS * 100.0).min(100.0) * 0.6
                + (aiclk / READER_MAX_AICLK_MHZ * 100.0).min(100.0) * 0.3
                + 10.0)
                .min(100.0);
            assert!((util - expected).abs() < 0.01, "util {util} vs {expected}");

            assert_eq!(sample(&out, "all_smi_gpu_frequency_mhz", i), aiclk);
            assert_eq!(
                sample(&out, "all_smi_gpu_temperature_celsius", i),
                sample(&out, "all_smi_tenstorrent_asic_temperature_celsius", i)
            );
            assert_eq!(
                sample(&out, "all_smi_tenstorrent_heartbeat", i),
                sample(&out, "all_smi_tenstorrent_arc0_health", i)
            );
            let tdp = sample(&out, "all_smi_tenstorrent_tdp_limit_watts", i) as u64;
            assert_eq!((tdp & 0xFFFF) as f64, power);
            assert_eq!(tdp >> 16, u64::from(TDP_LIMIT_WATTS));
            assert!(power < f64::from(TDP_LIMIT_WATTS));
            let current = sample(&out, "all_smi_tenstorrent_current_amperes", i);
            let tdc = sample(&out, "all_smi_tenstorrent_tdc_limit_amperes", i) as u64;
            assert_eq!((tdc & 0xFFFF) as f64, current);
            assert_eq!(sample(&out, "all_smi_gpu_memory_used_bytes", i), 0.0);
            assert_eq!(
                sample(&out, "all_smi_gpu_memory_total_bytes", i),
                READER_TOTAL_MEMORY_BYTES as f64
            );
        }
        let info = out
            .lines()
            .find(|l| l.starts_with("all_smi_gpu_info{"))
            .unwrap();
        let uuid = info
            .split("gpu_uuid=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .unwrap();
        assert!(info.contains(&format!("board_id=\"{uuid}\"")), "{info}");
        assert_eq!(uuid.len(), 16);
        assert!(uuid.starts_with("0000014"), "n300 board code: {uuid}");
    }
}
