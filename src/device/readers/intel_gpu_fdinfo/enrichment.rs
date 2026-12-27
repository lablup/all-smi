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

//! Sysinfo enrichment for the Intel per-process GPU memory pipeline.
//!
//! Split out of the parent module so the per-driver fdinfo parser
//! stays small and the sysinfo-coupled enrichment logic can grow
//! independently. The pure-Rust fdinfo work is fully tested via
//! synthetic procfs fixtures; this enrichment layer simply merges
//! the GPU-only `(pid, card_index, used_memory_bytes)` aggregates
//! with the cpu / user / state / rss metadata that sysinfo provides.
//!
//! Mirrors the AMD reader's `get_process_info` enrichment pattern
//! at `crate::device::readers::amd` so cross-vendor consumers see
//! a consistent `ProcessInfo` shape.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex, PoisonError};

use super::GpuProcessUsage;
use crate::device::types::ProcessInfo;

/// Enrich per-process Intel GPU usages with sysinfo metadata and assemble
/// the full `Vec<ProcessInfo>` the [`crate::device::traits::GpuReader`]
/// contract expects. The caller passes usages it already has, so a reader
/// that shares one `/proc` walk between its device rows and its process
/// rows does not walk again here.
///
/// `card_uuids` maps each Intel card index to the same UUID the
/// reader emits from `get_gpu_info` so consumers correlating
/// `ProcessInfo.device_uuid` against `GpuInfo.uuid` see consistent
/// identifiers.
///
/// Only the GPU PIDs are refreshed and turned into rows (issue #504). Of the
/// rest of the shared process table, only earlier GPU processes are looked at,
/// to drop the ones that exited.
pub fn intel_process_infos_from_usages(
    usages: Vec<GpuProcessUsage>,
    card_uuids: &HashMap<usize, String>,
) -> Vec<ProcessInfo> {
    use crate::device::process_list::refresh_rows_in_shared_table;
    use crate::utils::with_global_system;

    /// The GPU processes this function has put into the shared table, which
    /// lives as long as this set.
    static SEEN: LazyLock<Mutex<HashSet<u32>>> = LazyLock::new(Mutex::default);

    // Whatever a panic left behind is still a set of PIDs to look at.
    let lock_seen = || SEEN.lock().unwrap_or_else(PoisonError::into_inner);
    // An idle GPU costs nothing once its last process is gone from the table.
    if usages.is_empty() && lock_seen().is_empty() {
        return Vec::new();
    }

    let gpu_pids: HashSet<u32> = usages.iter().map(|u| u.pid).collect();
    let system_processes = with_global_system(|system| {
        refresh_rows_in_shared_table(system, &gpu_pids, &mut lock_seen())
    });
    let process_map: HashMap<u32, &ProcessInfo> =
        system_processes.iter().map(|p| (p.pid, p)).collect();

    gpu_rows(usages, card_uuids, |pid| process_map.get(&pid).copied())
}

/// The Intel GPU rows from fdinfo alone, with no sysinfo refresh, for the
/// TUI's `get_gpu_processes` (issue #504).
///
/// The collector merges these into its own process pass, which fills name,
/// CPU, memory and user exactly as it does for NVIDIA, so refreshing sysinfo
/// here would only duplicate that pass under the global `System` lock.
pub fn intel_gpu_rows_from_usages(
    usages: Vec<GpuProcessUsage>,
    card_uuids: &HashMap<usize, String>,
) -> Vec<ProcessInfo> {
    gpu_rows(usages, card_uuids, |_| None)
}

/// One row per fdinfo usage, enriched from `metadata` where it has the PID.
fn gpu_rows<'a>(
    usages: Vec<GpuProcessUsage>,
    card_uuids: &HashMap<usize, String>,
    metadata: impl Fn(u32) -> Option<&'a ProcessInfo>,
) -> Vec<ProcessInfo> {
    let mut out = Vec::with_capacity(usages.len());
    for usage in usages {
        // device_uuid for a card we no longer know is a contract bug —
        // emit an empty string rather than fabricating one.
        let uuid = card_uuids
            .get(&usage.card_index)
            .cloned()
            .unwrap_or_default();
        let sys_proc = metadata(usage.pid);
        out.push(ProcessInfo {
            device_id: usage.card_index,
            device_uuid: uuid,
            pid: usage.pid,
            process_name: sys_proc.map(|p| p.process_name.clone()).unwrap_or_default(),
            used_memory: usage.used_memory_bytes,
            cpu_percent: sys_proc.map(|p| p.cpu_percent).unwrap_or(0.0),
            memory_percent: sys_proc.map(|p| p.memory_percent).unwrap_or(0.0),
            memory_rss: sys_proc.map(|p| p.memory_rss).unwrap_or(0),
            memory_vms: sys_proc.map(|p| p.memory_vms).unwrap_or(0),
            user: sys_proc.map(|p| p.user.clone()).unwrap_or_default(),
            state: sys_proc.map(|p| p.state.clone()).unwrap_or_default(),
            start_time: sys_proc.map(|p| p.start_time.clone()).unwrap_or_default(),
            cpu_time: sys_proc.map(|p| p.cpu_time).unwrap_or(0),
            command: sys_proc.map(|p| p.command.clone()).unwrap_or_default(),
            ppid: sys_proc.map(|p| p.ppid).unwrap_or(0),
            threads: sys_proc.map(|p| p.threads).unwrap_or(0),
            uses_gpu: true,
            priority: sys_proc.map(|p| p.priority).unwrap_or(0),
            nice_value: sys_proc.map(|p| p.nice_value).unwrap_or(0),
            // Per-process engine-time utilization is the deferred
            // stretch goal of issue #247; v1 reports zero.
            gpu_utilization: 0.0,
        });
    }
    out
}
