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

//! Ownership and access control for the Windows service data directory
//! (issue #567).
//!
//! The service reads its configuration from, and writes its logs to,
//! `%PROGRAMDATA%\all-smi`. Both are trusted input of a process that runs
//! as LocalSystem by default, so the directories get an explicit
//! descriptor instead of whatever `%PROGRAMDATA%` hands down, and
//! anything another account owns or can write to is refused.
//!
//! What can be decided without a Win32 call lives here and in `verdict`
//! and is tested on every platform. `sys` reads and writes descriptors,
//! `dirs` prepares the service directories, and `account` resolves
//! account names; those three exist on Windows only.

#![cfg_attr(windows, warn(dead_code))]

use std::path::Path;

use super::scm;
use crate::common::paths;

#[cfg(windows)]
#[path = "win_acl_account.rs"]
mod account;
#[cfg(windows)]
#[path = "win_acl_dirs.rs"]
mod dirs;
#[cfg(windows)]
#[path = "win_acl_sys.rs"]
mod sys;
#[path = "win_acl_verdict.rs"]
mod verdict;

#[cfg(windows)]
pub use account::service_account_sid;
#[cfg(windows)]
pub use dirs::{ensure_secure_dir, prepare_dir_at_service_start, secure_log_files};
#[cfg(windows)]
pub use sys::{
    process_account_sid, process_is_elevated, verify, verify_config_file, verify_trusted,
};
pub use verdict::Policy;

/// LocalSystem.
pub const SID_LOCAL_SYSTEM: &str = "S-1-5-18";
/// `NT AUTHORITY\LocalService`.
pub const SID_LOCAL_SERVICE: &str = "S-1-5-19";
/// `NT AUTHORITY\NetworkService`.
pub const SID_NETWORK_SERVICE: &str = "S-1-5-20";
/// `BUILTIN\Administrators`.
pub const SID_ADMINISTRATORS: &str = "S-1-5-32-544";
/// `NT SERVICE\TrustedInstaller`, the owner of most files Windows ships.
pub const SID_TRUSTED_INSTALLER: &str =
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";

/// Read and execute.
const READ_RIGHTS: &str = "0x1200a9";
/// Modify: create, append to, and prune, without changing permissions.
const MODIFY_RIGHTS: &str = "0x1301bf";

/// Which of the two service directories a descriptor is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirRole {
    /// `%PROGRAMDATA%\all-smi`, which holds `config.toml`.
    AppData,
    /// `%PROGRAMDATA%\all-smi\logs`.
    Logs,
}

impl DirRole {
    /// The account that may write to the directory besides the system and
    /// Administrators: the service's own, and only to the logs.
    pub fn writer(self, account: Option<&str>) -> Option<&str> {
        match self {
            Self::AppData => None,
            Self::Logs => account,
        }
    }
}

/// The security descriptor of a service directory, in SDDL.
///
/// Owned by Administrators, with inheritance from the parent disabled.
/// Users can read the application directory, because an interactive
/// `all-smi` uses the machine-wide config as a discovery candidate, but
/// have no access to the logs. `service_sid` is the string SID of a
/// `--service-user` account, or `None` for LocalSystem.
pub fn sddl_for(role: DirRole, service_sid: Option<&str>) -> String {
    let (base, service_rights) = match role {
        DirRole::AppData => (
            "O:BAG:SYD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)",
            READ_RIGHTS,
        ),
        DirRole::Logs => (
            "O:BAG:SYD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)",
            MODIFY_RIGHTS,
        ),
    };
    match service_sid {
        Some(sid) => format!("{base}(A;OICI;{service_rights};;;{sid})"),
        None => base.to_string(),
    }
}

/// The descriptor of an existing log file, matching what a new one gets
/// from the `logs` directory.
pub fn log_file_sddl(service_sid: Option<&str>) -> String {
    let base = "O:BAG:SYD:PAI(A;;FA;;;SY)(A;;FA;;;BA)";
    match service_sid {
        Some(sid) => format!("{base}(A;;{MODIFY_RIGHTS};;;{sid})"),
        None => base.to_string(),
    }
}

/// Whether `name` is one the rolling appender gives a log file. Windows
/// names are case-insensitive.
pub fn is_log_file_name(name: &str) -> bool {
    name.to_ascii_lowercase()
        .strip_prefix(scm::LOG_FILE_PREFIX)
        .and_then(|rest| rest.strip_suffix(scm::LOG_FILE_SUFFIX))
        .is_some_and(|date| date.len() > 2 && date.starts_with('.') && date.ends_with('.'))
}

/// Whether `sid` is an account only services run as.
pub fn is_service_account(sid: &str) -> bool {
    [SID_LOCAL_SYSTEM, SID_LOCAL_SERVICE, SID_NETWORK_SERVICE].contains(&sid)
        || sid.starts_with("S-1-5-80-")
}

/// The SID of a built-in service account given by name.
///
/// Matched here because an account lookup only knows the names of the
/// installed Windows language, while the Service Control Manager takes
/// these on every system.
pub fn builtin_account_sid(account: &str) -> Option<&'static str> {
    let upper = account.to_ascii_uppercase();
    let name = match upper.split_once('\\') {
        Some(("NT AUTHORITY", "SYSTEM")) | Some((".", "LOCALSYSTEM")) => "LOCALSYSTEM",
        Some(("NT AUTHORITY", name)) => name,
        Some(_) => return None,
        None => upper.as_str(),
    };
    match name {
        "LOCALSYSTEM" => Some(SID_LOCAL_SYSTEM),
        "LOCALSERVICE" | "LOCAL SERVICE" => Some(SID_LOCAL_SERVICE),
        "NETWORKSERVICE" | "NETWORK SERVICE" => Some(SID_NETWORK_SERVICE),
        _ => None,
    }
}

/// Drop an `energy.wal_path` the service cannot trust.
///
/// `parent_trusted` gets the parent of the tilde-expanded path and must
/// answer `false` for a directory that does not exist. `file_trusted`
/// gets the path itself and must answer `true` when there is no file yet.
/// `None` makes the service fall back to its own cache directory.
pub fn confine_wal_path(
    configured: Option<String>,
    parent_trusted: impl Fn(&Path) -> bool,
    file_trusted: impl Fn(&Path) -> bool,
) -> Option<String> {
    configured.filter(|raw| {
        let path = paths::expand_tilde(Path::new(raw));
        path.parent().is_some_and(parent_trusted) && file_trusted(&path)
    })
}

// Test modules live in sibling files to keep this one under the
// 500-line soft limit.
#[cfg(test)]
#[path = "win_acl_tests.rs"]
mod tests;
#[cfg(all(test, windows))]
#[path = "win_acl_windows_tests.rs"]
mod windows_tests;
