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

//! Install-time preparation of the Windows service data directory
//! (issue #567).

#![warn(dead_code)]

use std::path::Path;

use super::win_acl::{self, DirRole};
use super::{ServiceError, scm};

/// Create `app_dir` and its `logs` subdirectory with permissions of their
/// own, or take over existing ones, for a service running as `account`
/// (`None` is LocalSystem). Log files `previous` wrote are kept.
///
/// Done at install time, while the caller is elevated, so the service
/// account never has to create a directory under `%PROGRAMDATA%` itself.
fn prepare_program_data(
    app_dir: &Path,
    account: Option<&str>,
    previous: Option<&str>,
) -> Result<(), ServiceError> {
    let sid = win_acl::service_account_sid(account).map_err(|e| {
        ServiceError::Conflict(format!(
            "could not use the service account `{}`: {e}. Pass an existing account with \
             --service-user; no service was registered or changed.",
            account.unwrap_or_default()
        ))
    })?;
    let sid = sid.as_deref();
    let logs = app_dir.join(scm::LOG_DIR_NAME);
    for (dir, role) in [(app_dir, DirRole::AppData), (logs.as_path(), DirRole::Logs)] {
        win_acl::ensure_secure_dir(dir, role, sid).map_err(|e| match e.raw_os_error() {
            // Not a failed system call but a refusal, whose text names the
            // path and the remedy.
            None => ServiceError::Conflict(format!(
                "refusing to use the service data directory: {e}. No service was registered or \
                 changed; run the install again once this is resolved."
            )),
            Some(_) => ServiceError::Io(std::io::Error::new(
                e.kind(),
                format!("could not secure {}: {e}", dir.display()),
            )),
        })?;
    }

    // The account may be gone by now, in which case it owns nothing that
    // could be recognised.
    let previous = win_acl::service_account_sid(previous).ok().flatten();
    let owners: Vec<&str> = sid.into_iter().chain(previous.as_deref()).collect();
    for note in win_acl::secure_log_files(&logs, sid, &owners) {
        eprintln!("warning: {note}");
    }
    Ok(())
}

/// Run `register` only once the data directory is in order, so that no
/// service is created or reconfigured against a directory that was
/// refused.
///
/// When `register` fails, the directories go back to `previous`, the
/// account of the service that is still registered (`None` when there is
/// none, or it is LocalSystem).
pub(super) fn prepare_then_register<T>(
    app_dir: &Path,
    account: Option<&str>,
    previous: Option<&str>,
    register: impl FnOnce() -> Result<T, ServiceError>,
) -> Result<T, ServiceError> {
    prepare_program_data(app_dir, account, previous)?;
    register().inspect_err(|_| {
        if let Err(e) = prepare_program_data(app_dir, previous, account) {
            eprintln!(
                "warning: could not restore the permissions of {}: {e}",
                app_dir.display()
            );
        }
    })
}
