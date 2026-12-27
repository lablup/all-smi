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

use crate::device::common::warn_throttled;

/// Data structure for Intel Gaudi accelerator metrics
/// Parses CSV output from hl-smi command
#[derive(Debug, Default, Clone)]
pub struct GaudiMetricsData {
    /// Per-device metrics
    pub devices: Vec<GaudiDeviceMetrics>,
}

#[derive(Debug, Clone)]
pub struct GaudiDeviceMetrics {
    /// Device index
    pub index: u32,
    /// Device UUID
    pub uuid: String,
    /// Device name (e.g., "HL-325L")
    pub name: String,
    /// Driver version
    pub driver_version: String,
    /// Total memory in MiB
    pub memory_total: u64,
    /// Used memory in MiB
    pub memory_used: u64,
    /// Free memory in MiB
    pub memory_free: u64,
    /// Current power draw in Watts
    pub power_draw: f64,
    /// Maximum power limit in Watts
    pub power_max: f64,
    /// Temperature in Celsius
    pub temperature: u32,
    /// Utilization percentage (0-100)
    pub utilization: f64,
}

/// Map Habana Labs internal device names to human-friendly names
/// Based on Intel Gaudi product naming conventions
///
/// Model number format: HL-XYZ[suffix]
/// - X: Generation (1=Gaudi, 2=Gaudi 2, 3=Gaudi 3)
/// - YZ: Form factor and cooling
///   - 00: Mezzanine card
///   - 05: PCIe air-cooled
///   - 25: OAM (Open Accelerator Module)
///   - 28: OAM variant
///   - 38: UBB (Universal Baseboard)
///   - 88: High-density variant
/// - Suffix: L = Low-power, etc.
pub fn map_device_name(internal_name: &str) -> String {
    let name = internal_name.trim();

    // Gaudi 1 (original)
    if name.starts_with("HL-100") {
        return "Intel Gaudi".to_string();
    }

    // Gaudi 2 variants
    if name.starts_with("HL-2") {
        let variant = match name {
            n if n.starts_with("HL-200") => "Mezzanine",
            n if n.starts_with("HL-205") => "PCIe",
            n if n.starts_with("HL-225") => "OAM",
            _ => "",
        };
        return if variant.is_empty() {
            "Intel Gaudi 2".to_string()
        } else {
            format!("Intel Gaudi 2 {variant}")
        };
    }

    // Gaudi 3 variants
    if name.starts_with("HL-3") {
        let (variant, suffix) = match name {
            // PCIe variants
            n if n.starts_with("HL-325L") => ("PCIe", " LP"), // Low-power
            n if n.starts_with("HL-325") => ("PCIe", ""),
            // OAM variants
            n if n.starts_with("HL-328") => ("OAM", ""),
            // UBB (Universal Baseboard)
            n if n.starts_with("HL-338") => ("UBB", ""),
            // High-density
            n if n.starts_with("HL-388") => ("HLS", ""), // High-density Liquid-cooled Server
            _ => ("", ""),
        };
        return if variant.is_empty() {
            "Intel Gaudi 3".to_string()
        } else {
            format!("Intel Gaudi 3 {variant}{suffix}")
        };
    }

    // Future-proofing for Gaudi 4+
    if name.starts_with("HL-4") {
        return "Intel Gaudi 4".to_string();
    }
    if name.starts_with("HL-5") {
        return "Intel Gaudi 5".to_string();
    }

    // Unknown model - return original name with "Intel" prefix
    format!("Intel {name}")
}

impl Default for GaudiDeviceMetrics {
    fn default() -> Self {
        Self {
            index: 0,
            uuid: String::new(),
            name: String::new(),
            driver_version: String::new(),
            memory_total: 0,
            memory_used: 0,
            memory_free: 0,
            power_draw: 0.0,
            power_max: 0.0,
            temperature: 0,
            utilization: 0.0,
        }
    }
}

/// Parse hl-smi CSV output
/// Expected format: index,uuid,name,driver_version,memory.total,memory.used,memory.free,power.draw,power.max,temperature.aip,utilization.aip
/// A row that cannot be read is left out, so that one bad card does not hide
/// the others. It is an error when there are rows and none can be read.
/// Example: 0, 01P4-HL3090A0-18-U4V193-22-07-00, HL-325L, 1.22.1-97ec1a4, 131072 MiB, 672 MiB, 130400 MiB, 226 W, 850 W, 36 C, 0 %
pub fn parse_hlsmi_output(output: &str) -> Result<GaudiMetricsData, Box<dyn std::error::Error>> {
    let mut data = GaudiMetricsData::default();
    let mut last_error = None;

    for line in output.lines().map(str::trim).filter(|l| !l.is_empty()) {
        match parse_row(line) {
            Ok(device) => data.devices.push(device),
            Err(error) => {
                warn_throttled("hlsmi.row", || {
                    format!("Skipping unreadable hl-smi row '{line}': {error}")
                });
                last_error = Some(error);
            }
        }
    }

    match last_error {
        Some(error) if data.devices.is_empty() => Err(error),
        _ => Ok(data),
    }
}

/// Parse the CSV row of one device
fn parse_row(line: &str) -> Result<GaudiDeviceMetrics, Box<dyn std::error::Error>> {
    let parts: Vec<&str> = line.split(',').map(|s| s.trim()).collect();
    if parts.len() < 11 {
        return Err(format!("{} of 11 fields", parts.len()).into());
    }

    Ok(GaudiDeviceMetrics {
        index: parse_index(parts[0])?,
        uuid: parts[1].to_string(),
        name: parts[2].to_string(),
        driver_version: strip_driver_revision(parts[3]),
        memory_total: parse_memory_mib(parts[4])?,
        memory_used: parse_memory_mib(parts[5])?,
        memory_free: parse_memory_mib(parts[6])?,
        power_draw: parse_power(parts[7])?,
        power_max: parse_power(parts[8])?,
        temperature: parse_temperature(parts[9])?,
        utilization: parse_utilization(parts[10])?,
    })
}

/// Parse device index
fn parse_index(s: &str) -> Result<u32, Box<dyn std::error::Error>> {
    s.trim()
        .parse::<u32>()
        .map_err(|e| format!("Failed to parse index '{s}': {e}").into())
}

/// Parse memory value in MiB format (e.g., "131072 MiB" -> 131072)
fn parse_memory_mib(s: &str) -> Result<u64, Box<dyn std::error::Error>> {
    let s = s.trim().trim_end_matches("MiB").trim();
    s.parse::<u64>()
        .map_err(|e| format!("Failed to parse memory '{s}': {e}").into())
}

/// Parse power value in Watts format (e.g., "226 W" -> 226.0)
fn parse_power(s: &str) -> Result<f64, Box<dyn std::error::Error>> {
    let s = s.trim().trim_end_matches('W').trim();
    s.parse::<f64>()
        .map_err(|e| format!("Failed to parse power '{s}': {e}").into())
}

/// Parse temperature value in Celsius format (e.g., "36 C" -> 36)
fn parse_temperature(s: &str) -> Result<u32, Box<dyn std::error::Error>> {
    let s = s.trim().trim_end_matches('C').trim();
    s.parse::<u32>()
        .map_err(|e| format!("Failed to parse temperature '{s}': {e}").into())
}

/// Parse utilization percentage (e.g., "0 %" -> 0.0)
fn parse_utilization(s: &str) -> Result<f64, Box<dyn std::error::Error>> {
    let s = s.trim().trim_end_matches('%').trim();
    s.parse::<f64>()
        .map_err(|e| format!("Failed to parse utilization '{s}': {e}").into())
}

/// Strip revision suffix from driver version (e.g., "1.22.1-97ec1a4" -> "1.22.1")
fn strip_driver_revision(s: &str) -> String {
    let s = s.trim();
    // Find the last hyphen followed by what looks like a revision hash
    if let Some(idx) = s.rfind('-') {
        let suffix = &s[idx + 1..];
        // Check if suffix looks like a hex revision (alphanumeric, typically 7+ chars)
        if suffix.len() >= 6 && suffix.chars().all(|c| c.is_ascii_hexdigit()) {
            return s[..idx].to_string();
        }
    }
    s.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_hlsmi_output() {
        let output = "0, 01P4-HL3090A0-18-U4V193-22-07-00, HL-325L, 1.22.1-97ec1a4, 131072 MiB, 672 MiB, 130400 MiB, 226 W, 850 W, 36 C, 0 %\n\
                      1, 01P4-HL3090A0-18-U4V298-03-04-04, HL-325L, 1.22.1-97ec1a4, 131072 MiB, 672 MiB, 130400 MiB, 230 W, 850 W, 39 C, 0 %";

        let result = parse_hlsmi_output(output);
        assert!(result.is_ok());

        let data = result.unwrap();
        assert_eq!(data.devices.len(), 2);

        // Check first device
        assert_eq!(data.devices[0].index, 0);
        assert_eq!(data.devices[0].uuid, "01P4-HL3090A0-18-U4V193-22-07-00");
        assert_eq!(data.devices[0].name, "HL-325L");
        assert_eq!(data.devices[0].driver_version, "1.22.1");
        assert_eq!(data.devices[0].memory_total, 131072);
        assert_eq!(data.devices[0].memory_used, 672);
        assert_eq!(data.devices[0].memory_free, 130400);
        assert_eq!(data.devices[0].power_draw, 226.0);
        assert_eq!(data.devices[0].power_max, 850.0);
        assert_eq!(data.devices[0].temperature, 36);
        assert_eq!(data.devices[0].utilization, 0.0);

        // Check second device
        assert_eq!(data.devices[1].index, 1);
        assert_eq!(data.devices[1].temperature, 39);
    }

    #[test]
    fn an_unreadable_row_does_not_hide_the_other_cards() {
        let row = |index: u32, power: &str| {
            format!(
                "{index}, UUID-{index}, HL-325L, 1.22.1, 9 MiB, 1 MiB, 8 MiB, {power}, 850 W, 36 C, 0 %\n"
            )
        };
        let output = row(0, "226 W") + &row(1, "N/A") + "2, UUID-2\n" + &row(3, "230 W");
        let data = parse_hlsmi_output(&output).unwrap();
        let indices: Vec<u32> = data.devices.iter().map(|device| device.index).collect();
        assert_eq!(indices, [0, 3]);

        // Nothing readable is a failure, nothing at all is not.
        assert!(parse_hlsmi_output(&row(1, "N/A")).is_err());
        assert!(parse_hlsmi_output("2, UUID-2").is_err());
        assert!(parse_hlsmi_output("\n").unwrap().devices.is_empty());
    }

    #[test]
    fn test_map_device_name() {
        // Gaudi 1
        assert_eq!(map_device_name("HL-100"), "Intel Gaudi");

        // Gaudi 2 variants
        assert_eq!(map_device_name("HL-200"), "Intel Gaudi 2 Mezzanine");
        assert_eq!(map_device_name("HL-205"), "Intel Gaudi 2 PCIe");
        assert_eq!(map_device_name("HL-225"), "Intel Gaudi 2 OAM");

        // Gaudi 3 variants
        assert_eq!(map_device_name("HL-325"), "Intel Gaudi 3 PCIe");
        assert_eq!(map_device_name("HL-325L"), "Intel Gaudi 3 PCIe LP");
        assert_eq!(map_device_name("HL-328"), "Intel Gaudi 3 OAM");
        assert_eq!(map_device_name("HL-338"), "Intel Gaudi 3 UBB");
        assert_eq!(map_device_name("HL-388"), "Intel Gaudi 3 HLS");

        // Unknown model
        assert_eq!(map_device_name("HL-999"), "Intel HL-999");
    }

    #[test]
    fn test_parse_memory_mib() {
        assert_eq!(parse_memory_mib("131072 MiB").unwrap(), 131072);
        assert_eq!(parse_memory_mib("672 MiB").unwrap(), 672);
        assert_eq!(parse_memory_mib("130400 MiB").unwrap(), 130400);
    }

    #[test]
    fn test_parse_power() {
        assert_eq!(parse_power("226 W").unwrap(), 226.0);
        assert_eq!(parse_power("850 W").unwrap(), 850.0);
        assert_eq!(parse_power("0 W").unwrap(), 0.0);
    }

    #[test]
    fn test_parse_temperature() {
        assert_eq!(parse_temperature("36 C").unwrap(), 36);
        assert_eq!(parse_temperature("39 C").unwrap(), 39);
        assert_eq!(parse_temperature("0 C").unwrap(), 0);
    }

    #[test]
    fn test_parse_utilization() {
        assert_eq!(parse_utilization("0 %").unwrap(), 0.0);
        assert_eq!(parse_utilization("50 %").unwrap(), 50.0);
        assert_eq!(parse_utilization("100 %").unwrap(), 100.0);
    }

    #[test]
    fn test_strip_driver_revision() {
        // Standard revision format
        assert_eq!(strip_driver_revision("1.22.1-97ec1a4"), "1.22.1");
        assert_eq!(strip_driver_revision("1.20.0-abcdef1"), "1.20.0");

        // No revision suffix
        assert_eq!(strip_driver_revision("1.22.1"), "1.22.1");

        // Short suffix (not stripped)
        assert_eq!(strip_driver_revision("1.22.1-abc"), "1.22.1-abc");

        // Non-hex suffix (not stripped)
        assert_eq!(strip_driver_revision("1.22.1-release"), "1.22.1-release");

        // Whitespace handling
        assert_eq!(strip_driver_revision("  1.22.1-97ec1a4  "), "1.22.1");
    }
}
