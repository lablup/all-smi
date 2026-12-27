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
//! anything that is not owned by the system or by Administrators is
//! refused.
//!
//! The decisions (descriptor text, owner classification, the trust
//! verdict, the WAL confinement) are pure and tested on every platform.
//! The Win32 calls live in the `sys` submodule and exist on Windows only.

#![cfg_attr(windows, warn(dead_code))]

use std::path::Path;

use crate::common::paths;

#[cfg(windows)]
#[path = "win_acl_sys.rs"]
mod sys;
#[cfg(windows)]
pub use sys::{
    ensure_secure_dir, prepare_dir_at_service_start, service_account_sid, verify_trusted,
};

/// LocalSystem.
pub const SID_LOCAL_SYSTEM: &str = "S-1-5-18";
/// `BUILTIN\Administrators`.
pub const SID_ADMINISTRATORS: &str = "S-1-5-32-544";
/// `NT SERVICE\TrustedInstaller`, the owner of most files Windows ships.
pub const SID_TRUSTED_INSTALLER: &str =
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";

/// Which of the two service directories a descriptor is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirRole {
    /// `%PROGRAMDATA%\all-smi`, which holds `config.toml`.
    AppData,
    /// `%PROGRAMDATA%\all-smi\logs`.
    Logs,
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
        // 0x1200a9 is read and execute.
        DirRole::AppData => (
            "O:BAG:SYD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)",
            "0x1200a9",
        ),
        // 0x1301bf is modify: the account creates, appends to, and prunes
        // its own log files.
        DirRole::Logs => ("O:BAG:SYD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)", "0x1301bf"),
    };
    match service_sid {
        Some(sid) => format!("{base}(A;OICI;{service_rights};;;{sid})"),
        None => base.to_string(),
    }
}

/// Who owns a file or directory, as far as trust is concerned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerClass {
    System,
    Administrators,
    TrustedInstaller,
    /// Anyone else, with the string SID (or a note that there is none).
    Other(String),
}

impl OwnerClass {
    pub fn from_sid(sid: &str) -> Self {
        match sid {
            SID_LOCAL_SYSTEM => Self::System,
            SID_ADMINISTRATORS => Self::Administrators,
            SID_TRUSTED_INSTALLER => Self::TrustedInstaller,
            other => Self::Other(other.to_string()),
        }
    }
}

/// Decide whether `path` may be trusted by the service.
///
/// The error names the path, what is wrong with it, and what an
/// administrator can do about it.
pub fn trust_verdict(path: &Path, is_reparse_point: bool, owner: OwnerClass) -> Result<(), String> {
    let shown = path.display();
    if is_reparse_point {
        return Err(format!(
            "{shown} is a reparse point (a symbolic link or junction), which the service does not \
             follow; inspect it, then remove it"
        ));
    }
    match owner {
        OwnerClass::System | OwnerClass::Administrators | OwnerClass::TrustedInstaller => Ok(()),
        OwnerClass::Other(sid) => Err(format!(
            "{shown} is owned by {sid}, not by the system or Administrators; inspect it, then \
             remove it, or if it is your own, hand it to Administrators with \
             `icacls \"{shown}\" /setowner *{SID_ADMINISTRATORS}`"
        )),
    }
}

/// Drop an `energy.wal_path` whose parent directory cannot be trusted.
///
/// `parent_trusted` gets the parent of the tilde-expanded path and must
/// answer `false` for a directory that does not exist. `None` makes the
/// service fall back to its own cache directory.
pub fn confine_wal_path(
    configured: Option<String>,
    parent_trusted: impl Fn(&Path) -> bool,
) -> Option<String> {
    configured.filter(|raw| {
        paths::expand_tilde(Path::new(raw))
            .parent()
            .is_some_and(parent_trusted)
    })
}

// Test modules live in sibling files to keep this one under the
// 500-line soft limit.
#[cfg(test)]
#[path = "win_acl_tests.rs"]
mod tests;
