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

//! How much memory a decoded [`Snapshot`] holds.
//!
//! The length of the JSON it came from is not a safe stand-in: a row of
//! empty strings and zeros takes several times as much memory as text, and a
//! `detail` entry far more than that.

use std::collections::HashMap;
use std::mem::size_of;

use super::Snapshot;
use crate::device::CpuPlatformType;

/// What an allocation of `bytes` takes from the heap: the contents and 8 bytes
/// of bookkeeping, in steps of 16 and at least 32, as in glibc.
fn allocation(bytes: usize) -> usize {
    match bytes {
        0 => 0,
        bytes => (bytes + 8).next_multiple_of(16).max(32),
    }
}

fn text(strings: &[&String]) -> usize {
    strings.iter().map(|s| allocation(s.capacity())).sum()
}

/// The buffer of `rows` and what `heap_of` finds behind each row.
fn rows<T>(rows: &Vec<T>, heap_of: impl Fn(&T) -> usize) -> usize {
    allocation(rows.capacity() * size_of::<T>()) + rows.iter().map(heap_of).sum::<usize>()
}

fn section<T>(section: &Option<Vec<T>>, heap_of: impl Fn(&T) -> usize) -> usize {
    section.as_ref().map_or(0, |r| rows(r, heap_of))
}

fn detail(map: &HashMap<String, String>) -> usize {
    // One control byte per bucket. Their number is a power of two, and at
    // most 7 of 8 are in use (3 of 4 in the smallest table).
    let buckets = match map.capacity() {
        0 => 0,
        capacity => (capacity * 8 / 7).next_power_of_two(),
    };
    let entries: usize = map.iter().map(|(k, v)| text(&[k, v])).sum();
    allocation(buckets * (size_of::<(String, String)>() + 1)) + entries
}

impl Snapshot {
    /// An estimate of the heap memory this snapshot holds, in bytes.
    pub(crate) fn heap_bytes(&self) -> usize {
        let gpus = section(&self.gpus, |g| {
            text(&[
                &g.uuid,
                &g.time,
                &g.name,
                &g.device_type,
                &g.host_id,
                &g.hostname,
                &g.instance,
            ]) + g.gsp_firmware_version.as_ref().map_or(0, |v| text(&[v]))
                + rows(&g.nvlink_remote_devices, |_| 0)
                + detail(&g.detail)
        });
        let cpus = section(&self.cpus, |c| {
            let platform = match &c.platform_type {
                CpuPlatformType::Other(name) => text(&[name]),
                _ => 0,
            };
            text(&[
                &c.host_id,
                &c.hostname,
                &c.instance,
                &c.cpu_model,
                &c.architecture,
                &c.time,
            ]) + platform
                + rows(&c.per_socket_info, |_| 0)
                + rows(&c.per_core_utilization, |_| 0)
                + rows(&c.cpu_tiers, |t| text(&[&t.label]))
        });
        let memory = section(&self.memory, |m| {
            text(&[&m.host_id, &m.hostname, &m.instance, &m.time])
        });
        let chassis = section(&self.chassis, |c| {
            text(&[&c.host_id, &c.hostname, &c.instance, &c.time])
                + c.thermal_pressure.as_ref().map_or(0, |v| text(&[v]))
                + rows(&c.fan_speeds, |f| text(&[&f.name]))
                + rows(&c.psu_status, |p| text(&[&p.name]))
                + detail(&c.detail)
        });
        let processes = section(&self.processes, |p| {
            text(&[
                &p.device_uuid,
                &p.process_name,
                &p.user,
                &p.state,
                &p.start_time,
                &p.command,
            ])
        });
        let storage = section(&self.storage, |s| {
            text(&[&s.mount_point, &s.host_id, &s.hostname])
        });
        let errors = rows(&self.errors, |e| text(&[&e.section, &e.kind, &e.message]));

        text(&[&self.timestamp, &self.hostname])
            + gpus
            + cpus
            + memory
            + chassis
            + processes
            + storage
            + errors
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::ProcessInfo;

    /// An allocator hands out at least 32 bytes, however short the text is.
    #[test]
    fn short_strings_are_charged_for_a_whole_allocation() {
        let text = || "x".to_string();
        let row = || ProcessInfo {
            device_id: 0,
            device_uuid: text(),
            pid: 1,
            process_name: text(),
            used_memory: 0,
            cpu_percent: 0.0,
            memory_percent: 0.0,
            memory_rss: 0,
            memory_vms: 0,
            user: text(),
            state: text(),
            start_time: text(),
            cpu_time: 0,
            command: text(),
            ppid: 0,
            threads: 0,
            uses_gpu: false,
            priority: 0,
            nice_value: 0,
            gpu_utilization: 0.0,
        };
        const ROWS: usize = 100;
        let mut snapshot = Snapshot::new(String::new());
        let empty = snapshot.heap_bytes();
        snapshot.processes = Some((0..ROWS).map(|_| row()).collect());
        let held = ROWS * (size_of::<ProcessInfo>() + 6 * 32);
        let charged = snapshot.heap_bytes() - empty;
        assert!(charged >= held, "{charged} bytes charged for {held}");
        assert!(charged < held + held / 10, "{charged} bytes for {held}");
    }
}
