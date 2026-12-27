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

//! The process list of a caller that collects it again and again (issue #577).

use super::{ProcessScope, collect_process_rows_scoped};
use crate::device::traits::GpuReader;
use crate::device::types::ProcessInfo;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::{
    collections::{HashMap, HashSet},
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::{
    ProcessSampler,
    collect::{collect_process_rows_scoped_with, refresh_pids},
    process_row_refresh_kind, refresh_processes,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::utils::system::with_global_system;

/// Every how many collections sysinfo reads the whole process table, as in the
/// TUI.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const FULL_REFRESH_INTERVAL: u32 = 5;

/// The first collection this long after one of those reads makes another. A
/// caller with a long interval has little to gain from fewer of them, and would
/// show a process minutes after it started. Five collections at the default API
/// interval.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const FULL_REFRESH_MAX_AGE: Duration = Duration::from_secs(15);

/// [`collect_process_rows_scoped`] for a caller that repeats it.
///
/// With [`ProcessScope::All`] on Linux and macOS, sysinfo reads the whole
/// process table only on every fifth collection, or on the first one 15 seconds
/// after the last read. In between, the known processes are sampled natively,
/// which gives current CPU, memory, state and run time for each of them and
/// drops the ones that exited. A process that does not use a GPU is therefore
/// reported up to four collections, and at most about 15 seconds, later than
/// with the function. A GPU process is always reported at once. Everything else
/// is the same.
///
/// No reader on macOS lists system processes so far, so there this never reads
/// the table.
#[derive(Default)]
pub struct ProcessTable {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    state: Mutex<TableState>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Default)]
struct TableState {
    sampler: ProcessSampler,
    rows: HashMap<u32, ProcessInfo>,
    /// When the whole table was last read, and the collections since.
    last_full: Option<Instant>,
    since_full: u32,
    #[cfg(test)]
    full_refreshes: u32,
}

impl ProcessTable {
    /// The process list for this collection.
    pub fn collect<R: AsRef<dyn GpuReader>>(
        &self,
        readers: &[R],
        scope: ProcessScope,
    ) -> Vec<ProcessInfo> {
        // A reader that finds its processes by name in the shared table needs
        // that table read in full before every collection.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if scope == ProcessScope::All
            && !readers
                .iter()
                .any(|r| r.as_ref().gpu_processes_need_process_names())
        {
            return collect_process_rows_scoped_with(
                readers,
                scope,
                |gpu_pids| self.system_rows(gpu_pids, Instant::now()),
                |_| Vec::new(),
            );
        }
        collect_process_rows_scoped(readers, scope)
    }

    /// One row per process on the host.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn system_rows(&self, gpu_pids: &HashSet<u32>, now: Instant) -> Vec<ProcessInfo> {
        // The state is a cache of plain values that stays usable after a panic.
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let state = &mut *state;
        let tracked: Vec<sysinfo::Pid> = state
            .rows
            .keys()
            .map(|pid| sysinfo::Pid::from_u32(*pid))
            .collect();
        let full = tracked.is_empty()
            || state.since_full + 1 >= FULL_REFRESH_INTERVAL
            || state
                .last_full
                .is_none_or(|at| now.saturating_duration_since(at) >= FULL_REFRESH_MAX_AGE);
        if full {
            state.last_full = Some(now);
            state.since_full = 0;
            #[cfg(test)]
            {
                state.full_refreshes += 1;
            }
        } else {
            state.since_full += 1;
        }

        with_global_system(|system| {
            let (mut rows, _) = refresh_processes(
                system,
                &mut state.sampler,
                &tracked,
                full,
                gpu_pids,
                &mut state.rows,
            );
            // A process that started to use the GPU since the last full read.
            // From here on it is known like the others, so it stays listed when
            // it lets go of the GPU.
            let unknown: HashSet<u32> = gpu_pids
                .iter()
                .filter(|pid| !state.rows.contains_key(pid))
                .copied()
                .collect();
            if !unknown.is_empty() {
                let found = refresh_pids(system, &unknown, process_row_refresh_kind());
                // The start of the interval its next CPU reading covers.
                state.sampler.sample(found.iter().map(|row| row.pid));
                state
                    .rows
                    .extend(found.iter().map(|row| (row.pid, row.clone())));
                rows.extend(found);
                rows.sort_by_key(|row| row.pid);
            }
            rows
        })
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[path = "table_tests.rs"]
mod tests;
