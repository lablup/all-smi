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

//! Injected WAL file failures for tests.
//!
//! The flush task does its file work on blocking threads, so the failures
//! are keyed by path rather than by thread. Every test uses its own temporary
//! directory, so tests running in parallel do not see each other's.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Fault {
    /// Opening the file for appending.
    Open,
    /// Appending one record.
    Write,
    /// Syncing the appended records, which stay in the writer's buffer.
    Sync,
    /// The blocking task of a flush cycle, after it wrote its batch.
    Panic,
    /// Renaming the compacted file over this path.
    Rename,
}

/// Operations to let through, then operations to fail.
#[derive(Clone, Copy, Debug, Default)]
struct Plan {
    skip: usize,
    fail: usize,
}

type Faults = HashMap<(PathBuf, Fault), Plan>;

static FAULTS: LazyLock<Mutex<Faults>> = LazyLock::new(Mutex::default);

fn faults() -> MutexGuard<'static, Faults> {
    FAULTS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Make the next `fail` operations of this kind on `path` fail.
pub(super) fn inject(path: &Path, fault: Fault, fail: usize) {
    inject_after(path, fault, 0, fail);
}

/// Let `skip` operations of this kind on `path` through, then fail `fail`.
pub(super) fn inject_after(path: &Path, fault: Fault, skip: usize, fail: usize) {
    faults().insert((path.to_path_buf(), fault), Plan { skip, fail });
}

/// Injected failures that have not happened yet.
pub(super) fn remaining(path: &Path, fault: Fault) -> usize {
    let key = (path.to_path_buf(), fault);
    faults().get(&key).map_or(0, |plan| plan.fail)
}

/// Called by the code under test before the real operation.
pub(super) fn check(path: &Path, fault: Fault) -> io::Result<()> {
    match faults().get_mut(&(path.to_path_buf(), fault)) {
        Some(plan) if plan.skip > 0 => {
            plan.skip -= 1;
            Ok(())
        }
        Some(plan) if plan.fail > 0 => {
            plan.fail -= 1;
            Err(io::Error::other(format!("injected {fault:?} failure")))
        }
        _ => Ok(()),
    }
}
