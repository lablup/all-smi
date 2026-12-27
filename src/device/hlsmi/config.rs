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

use std::time::Duration;

use super::store::MIN_STALE_AFTER;
use crate::device::common::warn_throttled;

/// `-l` value used when the configured one is not acceptable.
const DEFAULT_INTERVAL_SECS: u64 = 3;

/// The `-l` values hl-smi is started with, in seconds.
const INTERVAL_RANGE_SECS: std::ops::RangeInclusive<u64> = 1..=60;

/// Shortest [`HlsmiConfig::silent_after`].
const MIN_SILENT_AFTER: Duration = Duration::from_secs(300);

/// Configuration for the hl-smi monitoring system
#[derive(Debug, Clone)]
pub struct HlsmiConfig {
    /// Interval in seconds for hl-smi collection
    pub interval_secs: u64,
    /// Monitoring thread sleep duration in seconds
    pub monitor_interval_secs: u64,
    /// Query fields for hl-smi command
    pub query_fields: Vec<String>,
}

impl Default for HlsmiConfig {
    fn default() -> Self {
        Self {
            interval_secs: DEFAULT_INTERVAL_SECS,
            monitor_interval_secs: 5,
            query_fields: vec![
                "index".to_string(),
                "uuid".to_string(),
                "name".to_string(),
                "driver_version".to_string(),
                "memory.total".to_string(),
                "memory.used".to_string(),
                "memory.free".to_string(),
                "power.draw".to_string(),
                "power.max".to_string(),
                "temperature.aip".to_string(),
                "utilization.aip".to_string(),
            ],
        }
    }
}

impl HlsmiConfig {
    /// Create a new configuration for a collection interval in seconds.
    ///
    /// hl-smi runs with the closest interval it is allowed to have. A longer
    /// collection interval then reads values that are at most that old.
    pub fn with_interval_secs(interval_secs: u64) -> Self {
        Self {
            interval_secs: interval_secs
                .clamp(*INTERVAL_RANGE_SECS.start(), *INTERVAL_RANGE_SECS.end()),
            ..Default::default()
        }
    }

    /// Validate a query field to prevent command injection
    fn validate_query_field(field: &str) -> bool {
        // Only allow alphanumeric characters, dots, and underscores
        field
            .chars()
            .all(|c| c.is_alphanumeric() || c == '.' || c == '_')
            && field.len() <= 32
        // Reasonable length limit
    }

    /// Validate and sanitize the configuration
    fn validate(&self) -> Result<(), String> {
        // Validate interval is reasonable
        if !INTERVAL_RANGE_SECS.contains(&self.interval_secs) {
            return Err(format!(
                "Invalid interval: {}s. Must be between 1s and 60s",
                self.interval_secs
            ));
        }

        // Validate query fields
        for field in &self.query_fields {
            if !Self::validate_query_field(field) {
                return Err(format!(
                    "Invalid query field: '{field}'. Only alphanumeric, dot, and underscore allowed"
                ));
            }
        }

        Ok(())
    }

    /// The interval hl-smi is started with.
    fn effective_interval_secs(&self) -> u64 {
        match self.validate() {
            Ok(()) => self.interval_secs,
            Err(_) => DEFAULT_INTERVAL_SECS,
        }
    }

    /// How old hl-smi data may get before it is reported as missing: three
    /// intervals, but not under 15 s.
    pub fn stale_after(&self) -> Duration {
        Duration::from_secs(3 * self.effective_interval_secs()).max(MIN_STALE_AFTER)
    }

    /// How long a running hl-smi may report nothing before it is replaced.
    ///
    /// Much longer than [`Self::stale_after`], because hl-smi may buffer what
    /// it writes to a pipe. With one card a 4 KiB buffer holds about 35
    /// intervals, and a child killed before that would never report at all.
    pub fn silent_after(&self) -> Duration {
        Duration::from_secs(40 * self.effective_interval_secs()).max(MIN_SILENT_AFTER)
    }

    /// Get the command-line arguments for hl-smi
    pub fn get_hlsmi_args(&self) -> Vec<String> {
        // Validate configuration before generating arguments
        if let Err(e) = self.validate() {
            warn_throttled("hlsmi.config", || {
                format!("hl-smi config validation failed: {e}")
            });
            // Return safe defaults
            return vec![
                "-Q".to_string(),
                "index,uuid,name,driver_version,memory.total,memory.used,memory.free,power.draw,power.max,temperature.aip,utilization.aip".to_string(),
                "--format".to_string(),
                "csv,noheader".to_string(),
                "-l".to_string(),
                DEFAULT_INTERVAL_SECS.to_string(),
            ];
        }

        vec![
            "-Q".to_string(),
            self.query_fields.join(","),
            "--format".to_string(),
            "csv,noheader".to_string(),
            "-l".to_string(),
            self.interval_secs.to_string(),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config() {
        let config = HlsmiConfig::default();
        assert_eq!(config.interval_secs, 3);
        assert_eq!(config.monitor_interval_secs, 5);
        assert_eq!(config.query_fields.len(), 11);
    }

    #[test]
    fn test_config_with_interval() {
        let config = HlsmiConfig::with_interval_secs(5);
        assert_eq!(config.interval_secs, 5);
    }

    #[test]
    fn an_interval_outside_the_range_is_clamped() {
        for (interval, used) in [(0, "1"), (1, "1"), (60, "60"), (61, "60"), (u64::MAX, "60")] {
            let config = HlsmiConfig::with_interval_secs(interval);
            let args = config.get_hlsmi_args();
            assert_eq!(args.last().map(String::as_str), Some(used), "{interval}");
        }
    }

    #[test]
    fn staleness_follows_the_interval_hlsmi_runs_with() {
        let stale_after = |interval| HlsmiConfig::with_interval_secs(interval).stale_after();
        assert_eq!(stale_after(2), Duration::from_secs(15));
        assert_eq!(stale_after(10), Duration::from_secs(30));
        // Clamped, so hl-smi runs with `-l 60`.
        assert_eq!(stale_after(3600), Duration::from_secs(180));
    }

    #[test]
    fn a_child_that_fills_a_buffer_first_is_not_silent() {
        let silent_after = |interval| HlsmiConfig::with_interval_secs(interval).silent_after();
        assert_eq!(silent_after(2), Duration::from_secs(300));
        assert_eq!(silent_after(10), Duration::from_secs(400));
        assert_eq!(silent_after(3600), Duration::from_secs(2400));
    }

    #[test]
    fn test_validate_query_field() {
        assert!(HlsmiConfig::validate_query_field("index"));
        assert!(HlsmiConfig::validate_query_field("memory.total"));
        assert!(HlsmiConfig::validate_query_field("utilization.aip"));
        assert!(!HlsmiConfig::validate_query_field("invalid;field"));
        assert!(!HlsmiConfig::validate_query_field("invalid|field"));
    }

    #[test]
    fn test_get_hlsmi_args() {
        let config = HlsmiConfig::default();
        let args = config.get_hlsmi_args();
        assert!(args.contains(&"-Q".to_string()));
        assert!(args.contains(&"--format".to_string()));
        assert!(args.contains(&"csv,noheader".to_string()));
        assert!(args.contains(&"-l".to_string()));
        assert!(args.contains(&"3".to_string()));
    }
}
