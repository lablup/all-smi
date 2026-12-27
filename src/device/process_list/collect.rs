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

//! One deduplicated process list for a whole reader set (issue #505).

use std::collections::HashSet;

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

use super::{
    ProcessScope, get_all_processes, merge_gpu_processes, process_row_refresh_kind, rows_for_pids,
};
use crate::device::traits::GpuReader;
use crate::device::types::ProcessInfo;
use crate::utils::system::with_global_system;

/// One process list for a reader set: GPU rows from every reader, at most one
/// system process pass, one merge.
///
/// Rows are unique per `(pid, device_uuid)`, a PID with no GPU row appears
/// exactly once, and a PID with a GPU row from any reader has no baseline
/// (`uses_gpu: false`) row. Non-GPU processes are listed only when at least
/// one reader reports [`GpuReader::includes_system_processes`]; otherwise the
/// result is the deduplicated union of the readers' GPU rows.
pub fn collect_process_rows(readers: &[Box<dyn GpuReader>]) -> Vec<ProcessInfo> {
    collect_process_rows_scoped(readers, ProcessScope::All)
}

/// [`collect_process_rows`] limited to `scope`.
///
/// [`ProcessScope::All`] is [`collect_process_rows`]. [`ProcessScope::Gpu`]
/// returns accelerator rows only: metadata is read for the readers' GPU PIDs
/// and for no other process, so another process's user and command line are
/// never collected. Reader sets that list no system processes return the same
/// rows for both scopes.
///
/// `R` is a `Box` or an `Arc` of a reader.
pub fn collect_process_rows_scoped<R: AsRef<dyn GpuReader>>(
    readers: &[R],
    scope: ProcessScope,
) -> Vec<ProcessInfo> {
    // Such a reader matches process names in the shared table, which the
    // whole-system pass keeps filled. Nothing else fills it under `Gpu`, so
    // read the names. CPU usage has to come from this pass as well: every
    // sysinfo refresh of a process restarts its CPU measurement, so one taken
    // by the PID pass below would cover only the moment between the two.
    let names_read = scope == ProcessScope::Gpu
        && readers
            .iter()
            .any(|r| r.as_ref().gpu_processes_need_process_names());
    if names_read {
        with_global_system(|system| {
            system.refresh_processes_specifics(
                ProcessesToUpdate::All,
                true,
                ProcessRefreshKind::nothing().with_cpu().without_tasks(),
            );
        });
    }

    collect_process_rows_scoped_with(
        readers,
        scope,
        |gpu_pids| {
            with_global_system(|system| {
                system.refresh_processes_specifics(
                    ProcessesToUpdate::All,
                    true,
                    process_row_refresh_kind(),
                );
                system.refresh_memory();
                get_all_processes(system, gpu_pids)
            })
        },
        |gpu_pids| {
            with_global_system(|system| {
                if names_read {
                    let kind = process_row_refresh_kind().without_cpu();
                    refresh_pids(system, gpu_pids, kind)
                } else {
                    refresh_rows_for_pids(system, gpu_pids)
                }
            })
        },
    )
}

/// Rows for `pids` alone, after refreshing just those processes and the
/// memory totals in `system`.
///
/// For a reader that needs the name, user, CPU and memory of its accelerator
/// processes: the cost follows their number and not that of all processes.
/// Processes in `system` that have exited are dropped, so a caller that only
/// ever asks for some PIDs does not collect the dead ones. PIDs that do not
/// exist have no row.
pub fn refresh_rows_for_pids(system: &mut System, pids: &HashSet<u32>) -> Vec<ProcessInfo> {
    drop_exited_processes(system, pids);
    refresh_pids(system, pids, process_row_refresh_kind())
}

pub(super) fn refresh_pids(
    system: &mut System,
    pids: &HashSet<u32>,
    kind: ProcessRefreshKind,
) -> Vec<ProcessInfo> {
    let list: Vec<Pid> = pids.iter().map(|pid| Pid::from_u32(*pid)).collect();
    system.refresh_processes_specifics(ProcessesToUpdate::Some(&list), true, kind);
    system.refresh_memory();
    rows_for_pids(system, pids)
}

/// Drop processes that exited since they last used a GPU.
///
/// A refresh limited to some PIDs only removes dead entries among those PIDs,
/// so without this every GPU process that ever ran would stay in the shared
/// table (on Windows together with an open process handle).
fn drop_exited_processes(system: &mut System, gpu_pids: &HashSet<u32>) {
    let others: Vec<Pid> = system
        .processes()
        .keys()
        .filter(|pid| !gpu_pids.contains(&pid.as_u32()))
        .copied()
        .collect();
    if !others.is_empty() {
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&others),
            true,
            ProcessRefreshKind::nothing().without_tasks(),
        );
    }
}

/// [`collect_process_rows_scoped`] with both process passes injected.
///
/// `all_rows` is the whole-system pass and `rows_for` the pass limited to the
/// given PIDs. At most one of them runs, at most once, and only when some
/// reader reports [`GpuReader::includes_system_processes`].
pub(super) fn collect_process_rows_scoped_with<R, A, S>(
    readers: &[R],
    scope: ProcessScope,
    all_rows: A,
    rows_for: S,
) -> Vec<ProcessInfo>
where
    R: AsRef<dyn GpuReader>,
    A: FnOnce(&HashSet<u32>) -> Vec<ProcessInfo>,
    S: FnOnce(&HashSet<u32>) -> Vec<ProcessInfo>,
{
    if !readers
        .iter()
        .any(|r| r.as_ref().includes_system_processes())
    {
        // GPU-only readers return GPU rows from `get_process_info`. Use it
        // rather than `get_gpu_processes`, which on Intel Linux yields bare
        // fdinfo rows with no name, user, CPU, or RSS.
        let mut gpu_rows = Vec::new();
        for reader in readers {
            gpu_rows.extend(reader.as_ref().get_process_info());
        }
        return merge_gpu_processes(Vec::new(), gpu_rows);
    }

    let mut gpu_rows = Vec::new();
    let mut gpu_pids = HashSet::new();
    for reader in readers {
        let (rows, pids) = reader.as_ref().get_gpu_processes();
        gpu_rows.extend(rows);
        gpu_pids.extend(pids);
    }
    let base_rows = match scope {
        ProcessScope::All => all_rows(&gpu_pids),
        ProcessScope::Gpu => rows_for(&gpu_pids),
    };
    merge_gpu_processes(base_rows, gpu_rows)
}
