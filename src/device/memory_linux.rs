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

use once_cell::sync::Lazy;
use std::fs;

use crate::device::container_info::ContainerInfo;
use crate::device::{MemoryInfo, MemoryReader};
use crate::utils::get_hostname;

// Cache container detection result globally to avoid repeated filesystem operations
static CONTAINER_INFO: Lazy<Option<ContainerInfo>> = Lazy::new(|| {
    let info = ContainerInfo::detect();
    if info.is_container { Some(info) } else { None }
});

pub struct LinuxMemoryReader {
    // Reference to the global container info
    container_info: &'static Option<ContainerInfo>,
}

impl Default for LinuxMemoryReader {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxMemoryReader {
    pub fn new() -> Self {
        LinuxMemoryReader {
            container_info: &CONTAINER_INFO,
        }
    }
}

/// The `/proc/meminfo` fields the reader uses, in bytes.
#[derive(Debug, Default, PartialEq, Eq)]
struct Meminfo {
    total_bytes: u64,
    available_bytes: u64,
    free_bytes: u64,
    buffers_bytes: u64,
    cached_bytes: u64,
    swap_total_bytes: u64,
    swap_free_bytes: u64,
}

impl Meminfo {
    fn parse(content: &str) -> Self {
        let mut info = Self::default();
        for line in content.lines() {
            let mut parts = line.split_whitespace();
            let (Some(key), Some(value)) = (parts.next(), parts.next()) else {
                continue;
            };
            let Ok(kib) = value.parse::<u64>() else {
                continue;
            };
            let bytes = kib.saturating_mul(1024);
            match key.trim_end_matches(':') {
                "MemTotal" => info.total_bytes = bytes,
                "MemAvailable" => info.available_bytes = bytes,
                "MemFree" => info.free_bytes = bytes,
                "Buffers" => info.buffers_bytes = bytes,
                "Cached" => info.cached_bytes = bytes,
                "SwapTotal" => info.swap_total_bytes = bytes,
                "SwapFree" => info.swap_free_bytes = bytes,
                _ => {}
            }
        }
        info
    }

    /// Zero when a virtualised `/proc/meminfo` reports more available than
    /// total, which used to wrap to a huge value.
    fn used_bytes(&self) -> u64 {
        self.total_bytes.saturating_sub(self.available_bytes)
    }

    fn swap_used_bytes(&self) -> u64 {
        self.swap_total_bytes.saturating_sub(self.swap_free_bytes)
    }
}

impl MemoryReader for LinuxMemoryReader {
    fn get_memory_info(&self) -> Vec<MemoryInfo> {
        let mut memory_info = Vec::new();

        // Check if we're in a container and have memory limits
        if let Some(container_info) = self.container_info
            && let Some((total, used, utilization)) = container_info.get_memory_stats()
        {
            // Use container memory limits
            let hostname = get_hostname();
            let now = jiff::ZonedDateTime::now();

            // For containers, we primarily care about the limit and usage
            // Other values like buffers/cached are from /proc/meminfo but less relevant
            memory_info.push(MemoryInfo {
                index: 0, // Overwritten by AllSmi::get_memory_info when flattening readers
                host_id: hostname.clone(),
                hostname: hostname.clone(),
                instance: hostname,
                total_bytes: total,
                used_bytes: used,
                available_bytes: total.saturating_sub(used),
                free_bytes: total.saturating_sub(used),
                buffers_bytes: 0,    // Not easily available in container context
                cached_bytes: 0,     // Not easily available in container context
                swap_total_bytes: 0, // Container swap is complex
                swap_used_bytes: 0,
                swap_free_bytes: 0,
                utilization,
                time: now.strftime("%Y-%m-%d %H:%M:%S").to_string(),
            });

            return memory_info;
        }

        // Fall back to reading /proc/meminfo for non-container or when container info is not available
        if let Ok(meminfo_content) = fs::read_to_string("/proc/meminfo") {
            let meminfo = Meminfo::parse(&meminfo_content);
            let used_bytes = meminfo.used_bytes();
            let swap_used_bytes = meminfo.swap_used_bytes();
            let Meminfo {
                total_bytes,
                available_bytes,
                free_bytes,
                buffers_bytes,
                cached_bytes,
                swap_total_bytes,
                swap_free_bytes,
            } = meminfo;

            // Calculate utilization percentage
            let utilization = if total_bytes > 0 {
                (used_bytes as f64 / total_bytes as f64) * 100.0
            } else {
                0.0
            };

            let hostname = get_hostname();
            let now = jiff::ZonedDateTime::now();

            memory_info.push(MemoryInfo {
                index: 0,                  // Overwritten by AllSmi::get_memory_info when flattening readers
                host_id: hostname.clone(), // For local mode, host_id is just the hostname
                hostname: hostname.clone(),
                instance: hostname,
                total_bytes,
                used_bytes,
                available_bytes,
                free_bytes,
                buffers_bytes,
                cached_bytes,
                swap_total_bytes,
                swap_used_bytes,
                swap_free_bytes,
                utilization,
                time: now.strftime("%Y-%m-%d %H:%M:%S").to_string(),
            });
        }

        memory_info
    }
}

#[cfg(test)]
#[path = "memory_linux/tests.rs"]
mod tests;
