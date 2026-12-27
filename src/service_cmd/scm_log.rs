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

//! File logging for the Windows service context (issue #311).
//!
//! Under the Service Control Manager the process has no console:
//! `println!` and the stdout `tracing` layer both write into a handle
//! nobody will ever read. `service run` therefore installs a rolling
//! file subscriber before it does anything else, so a service that fails
//! to start still leaves an explanation behind. [`file_log`] owns the files;
//! this module decides where they go and that nobody else can touch them.

#![warn(dead_code)]

use std::path::PathBuf;

use super::scm;
use super::win_acl::{self, DirRole};
use crate::api::file_log;
use crate::common::paths;

/// `%PROGRAMDATA%\all-smi`, which also holds the machine-wide config.
pub fn app_dir() -> PathBuf {
    paths::program_data_app_dir(&paths::program_data_root())
}

/// `%PROGRAMDATA%\all-smi\logs`.
pub fn log_dir() -> PathBuf {
    app_dir().join(scm::LOG_DIR_NAME)
}

/// Install the rolling file subscriber.
///
/// Returns the directory the logs were opened in, or a description of
/// why they could not be. The service goes on without a log file then: a
/// service that cannot write logs is degraded, not broken, and refusing to
/// export metrics because of it would be the worse outcome. The same
/// applies to a directory that cannot be trusted: nothing is written to
/// it. The caller can only send the reason to stderr, which the Service
/// Control Manager discards, so an operator learns it from an elevated
/// `all-smi service install`, which runs its own check and names the path.
pub fn init() -> Result<PathBuf, String> {
    let dir = log_dir();
    let refused = |e: String| format!("no log file will be written: {e}");
    let own_sid = win_acl::process_account_sid()
        .map_err(|e| refused(format!("could not determine the service account: {e}")))?;
    let mut notes = Vec::new();
    for (path, role) in [(&app_dir(), DirRole::AppData), (&dir, DirRole::Logs)] {
        notes.extend(win_acl::prepare_dir_at_service_start(path, role, &own_sid).map_err(refused)?);
    }

    let dir = file_log::init(&dir)?;
    for note in notes {
        tracing::warn!("{note}");
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_directory_sits_under_the_program_data_app_dir() {
        let dir = log_dir();
        assert!(dir.ends_with(scm::LOG_DIR_NAME), "got {}", dir.display());
        assert!(
            dir.starts_with(paths::program_data_root()),
            "logs must live under %PROGRAMDATA%: {}",
            dir.display()
        );
    }
}
