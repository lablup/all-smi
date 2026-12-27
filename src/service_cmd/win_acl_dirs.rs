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

//! Creating, adopting, and repairing the service directories, and taking
//! over the log files already in them.

#![warn(dead_code)]

use std::io;
use std::path::Path;

use windows::Win32::Foundation::ERROR_ALREADY_EXISTS;
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::Storage::FileSystem::CreateDirectoryW;
use windows::core::{BOOL, PCWSTR};

use super::sys::{
    LocalMem, descriptor_from_sddl, open_for_change, os_error, read_security, security_of,
    set_security, verify, wide,
};
use super::verdict::{OwnerClass, Policy, Refusal, trust_verdict};
use super::{
    DirRole, SID_LOCAL_SYSTEM, is_log_file_name, is_service_account, log_file_sddl, sddl_for,
};

fn refusal(refusal: Refusal) -> io::Error {
    io::Error::other(refusal.to_string())
}

/// Create `path` with the descriptor for `role`, or adopt an existing
/// directory: refuse a reparse point, a non-directory, an untrusted owner,
/// or one whose permissions someone else can change, then apply the owner
/// and the protected DACL. `account` is the SID of a `--service-user`
/// account, or `None` for LocalSystem.
///
/// A refusal is an error without an OS code (`raw_os_error()` is `None`).
/// A failed system call keeps its code.
///
/// Only the directory itself changes. Rewriting what is below it would
/// reach entries, links included, that someone else put there.
pub fn ensure_secure_dir(path: &Path, role: DirRole, account: Option<&str>) -> io::Result<()> {
    let descriptor = descriptor_from_sddl(&sddl_for(role, account))?;
    create_dir(path, &descriptor)?;

    // A new directory takes the same way as an existing one, because the
    // create call resolves the path by itself and may have followed a link.
    let file = match open_for_change(path) {
        Ok(file) => file,
        Err(e) => {
            // Prefer the reason, when there is one, over the bare code.
            verify(path, &Policy::adoption()).map_err(refusal)?;
            return Err(e);
        }
    };
    let security = security_of(&file)?;
    trust_verdict(path, &security, &Policy::adoption()).map_err(refusal)?;
    if !security.is_dir {
        return Err(io::Error::other(format!(
            "{} is not a directory; inspect it, then remove it",
            path.display()
        )));
    }
    set_security(&file, &descriptor)?;

    let secured = security_of(&file)?;
    trust_verdict(path, &secured, &Policy::strict(role.writer(account))).map_err(refusal)?;
    if !secured.dacl_protected {
        return Err(io::Error::other(format!(
            "{} still inherits its permissions after the change; its volume may not support them",
            path.display()
        )));
    }
    Ok(())
}

/// Create the directory, or do nothing when the name is taken.
fn create_dir(path: &Path, descriptor: &LocalMem) -> io::Result<()> {
    let name = wide(path.as_os_str())?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: BOOL(0),
    };
    // SAFETY: `name` is NUL-terminated, and `attributes` and the
    // descriptor it points to outlive the call.
    let created = unsafe { CreateDirectoryW(PCWSTR(name.as_ptr()), Some(&attributes)) };
    match created.map_err(os_error) {
        Err(e) if e.raw_os_error() != Some(ERROR_ALREADY_EXISTS.0 as i32) => Err(e),
        _ => Ok(()),
    }
}

/// Make one service directory usable when the service starts, and return
/// what to tell the operator about existing log files.
///
/// `own_sid` is the account the service runs as. Only LocalSystem creates
/// a missing directory or repairs one that still inherits its permissions
/// from `%PROGRAMDATA%`, as earlier releases left it; another account
/// needs `service install` for that. A protected DACL is never rewritten,
/// because an administrator may have adjusted it, but it has to pass the
/// same check.
pub fn prepare_dir_at_service_start(
    path: &Path,
    role: DirRole,
    own_sid: &str,
) -> Result<Vec<String>, String> {
    let with_remedy = |problem: String| {
        format!("{problem}; run `all-smi service install` from an elevated prompt to repair it")
    };
    let needs_repair = match read_security(path) {
        Ok(security) => !security.dacl_protected && own_sid == SID_LOCAL_SYSTEM,
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    };
    let mut notes = Vec::new();
    if needs_repair {
        ensure_secure_dir(path, role, None)
            .map_err(|e| with_remedy(format!("could not secure {}: {e}", path.display())))?;
        if role == DirRole::Logs {
            notes = secure_log_files(path, None, &[]);
        }
    }
    verify(path, &Policy::strict(role.writer(Some(own_sid))))
        .map_err(|refusal| with_remedy(refusal.problem))?;
    Ok(notes)
}

/// Give the log files already in `dir` the permissions a new one would
/// get, so that `account` can append to and prune them, and nobody else
/// can read them.
///
/// Call it once the directory itself is secured. A file that is not a
/// plain log file of a service account is removed, never followed. `owners`
/// lists further accounts whose files are kept, such as the one the
/// service used before. Returns one line for each removal and failure.
pub fn secure_log_files(dir: &Path, account: Option<&str>, owners: &[&str]) -> Vec<String> {
    let descriptor = match descriptor_from_sddl(&log_file_sddl(account)) {
        Ok(descriptor) => descriptor,
        Err(e) => return vec![format!("could not prepare the log file permissions: {e}")],
    };
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => return vec![format!("could not list {}: {e}", dir.display())],
    };
    entries
        .flatten()
        .filter(|entry| entry.file_name().to_str().is_some_and(is_log_file_name))
        .filter_map(|entry| secure_log_file(&entry.path(), &descriptor, owners))
        .collect()
}

fn secure_log_file(path: &Path, descriptor: &LocalMem, owners: &[&str]) -> Option<String> {
    let shown = path.display();
    let opened = open_for_change(path).and_then(|file| Ok((security_of(&file)?, file)));
    let problem = match opened {
        Ok((security, file)) => match own_log_file(path, &security, owners) {
            Ok(()) => {
                return set_security(&file, descriptor)
                    .err()
                    .map(|e| format!("could not set the permissions of {shown}: {e}"));
            }
            Err(refusal) => refusal.problem,
        },
        // Pruned by a running service since the directory was listed.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => format!("could not open {shown}: {e}"),
    };
    Some(match remove_entry(path) {
        Ok(()) => format!("removed a log file the service did not write: {problem}"),
        Err(e) => format!("{problem}; could not remove it: {e}"),
    })
}

/// Whether this is a regular, singly linked file a service account wrote.
/// Its current permissions do not matter, since they are replaced.
fn own_log_file(
    path: &Path,
    security: &super::verdict::Security,
    owners: &[&str],
) -> Result<(), Refusal> {
    let owner = match &security.owner {
        OwnerClass::Other(sid) if is_service_account(sid) || owners.contains(&sid.as_str()) => {
            Some(sid.as_str())
        }
        _ => None,
    };
    let policy = Policy {
        rights: 0,
        account: owner,
        file: true,
    };
    trust_verdict(path, security, &policy)
}

/// Remove the name itself. A link goes, its target stays, and a directory
/// goes only when it is empty.
fn remove_entry(path: &Path) -> io::Result<()> {
    std::fs::remove_file(path).or_else(|e| std::fs::remove_dir(path).map_err(|_| e))
}
