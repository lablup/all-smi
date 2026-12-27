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

//! Decides whether the service may trust a file or directory, given its
//! owner, access entries, and attributes. Pure, so it is tested on every
//! platform.

use std::path::Path;

use super::{SID_ADMINISTRATORS, SID_LOCAL_SYSTEM, SID_TRUSTED_INSTALLER};

const ADD_FILE: u32 = 0x2;
const ADD_SUBDIRECTORY: u32 = 0x4;
const DELETE_CHILD: u32 = 0x40;
/// Enough to turn an empty directory into a reparse point.
const WRITE_ATTRIBUTES: u32 = 0x100;
const DELETE: u32 = 0x1_0000;
const WRITE_DAC: u32 = 0x4_0000;
const WRITE_OWNER: u32 = 0x8_0000;
const GENERIC_ALL: u32 = 0x1000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;

/// Rights that change an object or, for a directory, what is in it. For a
/// file the first two mean writing and appending.
pub const CHANGE_CONTENT: u32 = ADD_FILE
    | ADD_SUBDIRECTORY
    | DELETE_CHILD
    | WRITE_ATTRIBUTES
    | DELETE
    | GENERIC_WRITE
    | CHANGE_PERMISSIONS;
/// Rights that would let the holder undo a repair of the permissions.
pub const CHANGE_PERMISSIONS: u32 = WRITE_DAC | WRITE_OWNER | GENERIC_ALL;

/// `CREATOR OWNER`, `CREATOR GROUP`, and `OWNER RIGHTS`. No token carries
/// the first two, and the third applies to the owner, who is checked.
const PLACEHOLDER_SIDS: [&str; 3] = ["S-1-3-0", "S-1-3-1", "S-1-3-4"];

fn is_trusted_sid(sid: &str) -> bool {
    [SID_LOCAL_SYSTEM, SID_ADMINISTRATORS, SID_TRUSTED_INSTALLER].contains(&sid)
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    Allow,
    Deny,
    /// A type this code does not interpret, so it may grant anything.
    Unknown,
}

/// One entry of an access control list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessEntry {
    pub kind: EntryKind,
    /// Applies to children only, not to the object itself.
    pub inherit_only: bool,
    pub mask: u32,
    pub sid: String,
}

/// The security-relevant facts about one file system object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Security {
    pub is_reparse_point: bool,
    pub is_dir: bool,
    /// Names this file has. More than one means it can be reached from
    /// another directory.
    pub links: u32,
    pub owner: OwnerClass,
    /// `None` when there is no list at all, which allows everyone
    /// everything.
    pub dacl: Option<Vec<AccessEntry>>,
    pub dacl_protected: bool,
}

/// What an object has to satisfy.
#[derive(Debug, Clone, Copy)]
pub struct Policy<'a> {
    /// Rights nobody but the system, Administrators, TrustedInstaller,
    /// and `account` may have. Zero leaves the entries unchecked.
    pub rights: u32,
    /// One more account that may hold them.
    pub account: Option<&'a str>,
    /// Require a regular file with a single name, which `account` may own.
    pub file: bool,
}

impl<'a> Policy<'a> {
    /// Nobody else can change the object.
    pub fn strict(account: Option<&'a str>) -> Self {
        Self {
            rights: CHANGE_CONTENT,
            account,
            file: false,
        }
    }

    /// Good enough to be repaired: nobody else can undo the repair.
    pub fn adoption() -> Self {
        Self {
            rights: CHANGE_PERMISSIONS,
            account: None,
            file: false,
        }
    }

    /// Nobody else can replace what is in the directory `path`. Adding to
    /// it is harmless, and by default every user may do so in `C:\`.
    pub fn ancestor(path: &Path) -> Self {
        // A volume's root directory can be neither deleted nor renamed, and
        // the default permissions of a data volume grant the right to.
        let own = if path.parent().is_some() { DELETE } else { 0 };
        Self {
            rights: DELETE_CHILD | CHANGE_PERMISSIONS | own,
            account: None,
            file: false,
        }
    }

    /// [`Policy::strict`] for a file the service reads or appends to.
    pub fn file(account: Option<&'a str>) -> Self {
        Self {
            file: true,
            ..Self::strict(account)
        }
    }
}

/// Why an object is not trusted, and what an administrator can do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub problem: String,
    pub remedy: String,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}; {}", self.problem, self.remedy)
    }
}

/// Decide whether `path` satisfies `policy`.
pub fn trust_verdict(path: &Path, security: &Security, policy: &Policy) -> Result<(), Refusal> {
    let shown = path.display();
    let remove = |problem: String| Refusal {
        problem,
        remedy: "inspect it, then remove it".to_string(),
    };
    let hand_over = |problem: String| Refusal {
        problem,
        remedy: format!(
            "inspect it, then remove it, or if it is your own, run `icacls \"{shown}\" /setowner \
             *{SID_ADMINISTRATORS}` and `icacls \"{shown}\" /reset`{}",
            if security.is_dir {
                ", then `all-smi service install` right away, all from an elevated prompt"
            } else {
                " from an elevated prompt"
            }
        ),
    };

    if security.is_reparse_point {
        return Err(remove(format!(
            "{shown} is a reparse point (a symbolic link or junction), which the service does not \
             follow"
        )));
    }
    if policy.file && security.is_dir {
        return Err(remove(format!("{shown} is not a regular file")));
    }
    if policy.file && security.links != 1 {
        return Err(remove(format!(
            "{shown} has {} hard links, so it is also reachable elsewhere",
            security.links
        )));
    }
    if let OwnerClass::Other(sid) = &security.owner
        && !(policy.file && policy.account == Some(sid.as_str()))
    {
        return Err(hand_over(format!(
            "{shown} is owned by {sid}, not by the system or Administrators"
        )));
    }

    if policy.rights == 0 {
        return Ok(());
    }
    let Some(entries) = &security.dacl else {
        return Err(hand_over(format!("{shown} has no access control list")));
    };
    for entry in entries.iter().filter(|entry| !entry.inherit_only) {
        match entry.kind {
            EntryKind::Deny => {}
            EntryKind::Unknown => {
                return Err(hand_over(format!(
                    "{shown} has an access entry of an unknown type"
                )));
            }
            EntryKind::Allow => {
                let sid = entry.sid.as_str();
                if entry.mask & policy.rights != 0
                    && !is_trusted_sid(sid)
                    && !PLACEHOLDER_SIDS.contains(&sid)
                    && policy.account != Some(sid)
                {
                    return Err(hand_over(format!("{shown} can be changed by {sid}")));
                }
            }
        }
    }
    Ok(())
}
