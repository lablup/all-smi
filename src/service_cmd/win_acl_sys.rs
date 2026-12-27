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

//! The Win32 half of [`super`]: reading, creating, and replacing security
//! descriptors.

#![warn(dead_code)]

use std::ffi::c_void;
use std::fs::OpenOptions;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::Path;

use windows::Wdk::Storage::FileSystem::RtlCreateServiceSid;
use windows::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_SUCCESS, HANDLE, HLOCAL, LocalFree, UNICODE_STRING,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    ConvertStringSidToSidW, GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    CheckTokenMembership, DACL_SECURITY_INFORMATION, GetSecurityDescriptorControl,
    LookupAccountNameW, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, SID_NAME_USE,
    SetFileSecurityW,
};
use windows::Win32::Storage::FileSystem::{
    CreateDirectoryW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, READ_CONTROL,
};
use windows::core::{BOOL, PCWSTR, PWSTR};

use super::{DirRole, OwnerClass, SID_LOCAL_SYSTEM, sddl_for, trust_verdict};

/// `SECURITY_MAX_SID_SIZE` (68 bytes), in `u32` units so the buffer is
/// aligned for a `SID`.
const MAX_SID_U32: usize = 17;

/// A block the security APIs allocated with `LocalAlloc`.
struct LocalMem(*mut c_void);

impl Drop for LocalMem {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer came from an API documented to be
            // released with `LocalFree`, and this guard is its only owner.
            unsafe {
                LocalFree(Some(HLOCAL(self.0)));
            }
        }
    }
}

/// Turn a `windows` error into an `io::Error` that carries the plain Win32
/// code rather than the HRESULT wrapped around it.
fn os_error(err: windows::core::Error) -> io::Error {
    let hr = err.code().0 as u32;
    let code = if hr & 0xFFFF_0000 == 0x8007_0000 {
        hr & 0xFFFF
    } else {
        hr
    };
    io::Error::from_raw_os_error(code as i32)
}

/// NUL-terminated UTF-16, refusing an interior NUL that would silently
/// shorten the string.
fn wide(text: &std::ffi::OsStr) -> io::Result<Vec<u16>> {
    let mut out: Vec<u16> = text.encode_wide().collect();
    if out.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the text contains a NUL character",
        ));
    }
    out.push(0);
    Ok(out)
}

/// Render a SID in its `S-1-...` form.
///
/// # Safety
///
/// `sid` must point to a valid SID.
unsafe fn sid_to_string(sid: PSID) -> io::Result<String> {
    let mut text = PWSTR::null();
    // SAFETY: `sid` is valid per this function's contract and `text` is a
    // live out-pointer.
    unsafe { ConvertSidToStringSidW(sid, &mut text) }.map_err(os_error)?;
    let _guard = LocalMem(text.0.cast());
    // SAFETY: on success `text` is a NUL-terminated string that lives
    // until `_guard` drops.
    unsafe { text.to_string() }.map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn descriptor_from_sddl(sddl: &str) -> io::Result<LocalMem> {
    let text = wide(sddl.as_ref())?;
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `text` is NUL-terminated and outlives the call, and
    // `descriptor` is a live out-pointer.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(text.as_ptr()),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
    }
    .map_err(os_error)?;
    Ok(LocalMem(descriptor.0))
}

/// The security-relevant facts about one file system object.
struct PathSecurity {
    is_reparse_point: bool,
    is_dir: bool,
    owner: OwnerClass,
    dacl_protected: bool,
}

/// Read them all through one handle, opened without following a reparse
/// point, so that the attributes and the owner describe the same object
/// even if the path is being swapped underneath.
fn read_security(path: &Path) -> io::Result<PathSecurity> {
    let file = OpenOptions::new()
        .access_mode((READ_CONTROL | FILE_READ_ATTRIBUTES).0)
        .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .open(path)?;
    let metadata = file.metadata()?;

    let mut owner = PSID::default();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the handle is open with READ_CONTROL for the duration of the
    // call, and both out-pointers are live.
    let status = unsafe {
        GetSecurityInfo(
            HANDLE(file.as_raw_handle()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut descriptor),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status.0 as i32));
    }
    let _guard = LocalMem(descriptor.0);

    let owner = if owner.0.is_null() {
        OwnerClass::Other("nobody (no owner is recorded)".to_string())
    } else {
        // SAFETY: a non-null owner points into the descriptor, which
        // `_guard` keeps alive.
        OwnerClass::from_sid(&unsafe { sid_to_string(owner) }?)
    };

    let mut control = 0u16;
    let mut revision = 0u32;
    // SAFETY: the descriptor is valid until `_guard` drops, and both
    // out-pointers are live.
    unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) }
        .map_err(os_error)?;

    Ok(PathSecurity {
        is_reparse_point: metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0,
        is_dir: metadata.is_dir(),
        owner,
        dacl_protected: control & SE_DACL_PROTECTED.0 != 0,
    })
}

fn verified_security(path: &Path) -> Result<PathSecurity, String> {
    let security = read_security(path)
        .map_err(|e| format!("could not read the owner of {}: {e}", path.display()))?;
    trust_verdict(path, security.is_reparse_point, security.owner.clone())?;
    Ok(security)
}

/// Check that `path` is not a reparse point and is owned by LocalSystem,
/// Administrators, or TrustedInstaller.
///
/// Works for files and directories. It looks at `path` only, not at its
/// ancestors, and a path that does not exist is an error.
pub fn verify_trusted(path: &Path) -> Result<(), String> {
    verified_security(path).map(|_| ())
}

/// Create `path` with the descriptor, or adopt an existing directory:
/// refuse a reparse point, a non-directory, or an untrusted owner, then
/// re-apply the owner and the protected DACL.
///
/// A refusal is an error without an OS code (`raw_os_error()` is `None`).
/// A failed system call keeps its code.
///
/// `SetFileSecurityW` changes this one directory only. The
/// `SetNamedSecurityInfoW` alternative also rewrites everything below it,
/// and a directory being repaired may hold entries, links included, that
/// someone else put there. Existing files keep the access they had.
pub fn ensure_secure_dir(path: &Path, sddl: &str) -> io::Result<()> {
    let descriptor = descriptor_from_sddl(sddl)?;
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
        Ok(()) => return Ok(()),
        Err(e) if e.raw_os_error() == Some(ERROR_ALREADY_EXISTS.0 as i32) => {}
        Err(e) => return Err(e),
    }

    let existing = verified_security(path).map_err(io::Error::other)?;
    if !existing.is_dir {
        return Err(io::Error::other(format!(
            "{} is not a directory; inspect it, then remove it",
            path.display()
        )));
    }
    // SAFETY: `name` is NUL-terminated and the descriptor is valid until
    // its guard drops.
    unsafe {
        SetFileSecurityW(
            PCWSTR(name.as_ptr()),
            OWNER_SECURITY_INFORMATION
                | DACL_SECURITY_INFORMATION
                | PROTECTED_DACL_SECURITY_INFORMATION,
            PSECURITY_DESCRIPTOR(descriptor.0),
        )
    }
    .ok()
    .map_err(os_error)
}

/// Make one service directory usable when the service starts.
///
/// A missing directory is created with the secure descriptor. An existing
/// one has to be trusted, and one that still inherits its access from
/// `%PROGRAMDATA%`, as earlier releases left it, is repaired. Only
/// LocalSystem can do that; a `--service-user` account uses what the
/// installer prepared. A protected DACL is left alone, because an
/// administrator may have adjusted it.
pub fn prepare_dir_at_service_start(path: &Path, role: DirRole) -> Result<(), String> {
    let secure = || {
        ensure_secure_dir(path, &sddl_for(role, None))
            .map_err(|e| format!("could not secure {}: {e}", path.display()))
    };
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => secure(),
        _ => {
            let security = verified_security(path)?;
            if !security.dacl_protected && running_as_local_system() {
                secure()?;
            }
            Ok(())
        }
    }
}

/// Whether this process runs as LocalSystem. A failed check counts as no.
fn running_as_local_system() -> bool {
    token_holds(SID_LOCAL_SYSTEM)
}

/// Whether the current token carries `sid` as an enabled identity.
fn token_holds(sid: &str) -> bool {
    let Ok(text) = wide(sid.as_ref()) else {
        return false;
    };
    let mut sid = PSID::default();
    // SAFETY: `text` is NUL-terminated and `sid` is a live out-pointer.
    if unsafe { ConvertStringSidToSidW(PCWSTR(text.as_ptr()), &mut sid) }.is_err() {
        return false;
    }
    let _guard = LocalMem(sid.0);
    let mut member = BOOL(0);
    // SAFETY: `sid` is valid until `_guard` drops. No token handle means
    // the token of the calling thread.
    unsafe { CheckTokenMembership(None, sid, &mut member) }.is_ok() && member.as_bool()
}

/// Resolve the account a service runs as to the string SID that needs its
/// own access entry, or `None` for LocalSystem, which always has one.
pub fn service_account_sid(account: Option<&str>) -> io::Result<Option<String>> {
    let Some(account) = account else {
        return Ok(None);
    };
    let sid = account_sid_string(account)?;
    Ok((sid != SID_LOCAL_SYSTEM).then_some(sid))
}

/// Resolve an account name to a string SID.
pub fn account_sid_string(account: &str) -> io::Result<String> {
    // The SCM spells a local account `.\name`, a form `LookupAccountNameW`
    // does not know. The bare name is searched on this computer first.
    let name = account.strip_prefix(r".\").unwrap_or(account);
    // "LocalSystem" is the SCM's own name, not an account name.
    if name.eq_ignore_ascii_case("LocalSystem") {
        return Ok(SID_LOCAL_SYSTEM.to_string());
    }

    let text = wide(name.as_ref())?;
    let mut sid = [0u32; MAX_SID_U32];
    let mut sid_len = size_of_val(&sid) as u32;
    let mut domain = [0u16; 256];
    let mut domain_len = domain.len() as u32;
    let mut kind = SID_NAME_USE::default();
    // SAFETY: `text` is NUL-terminated, and each buffer is passed with its
    // true size (bytes for the SID, characters for the domain).
    let found = unsafe {
        LookupAccountNameW(
            PCWSTR::null(),
            PCWSTR(text.as_ptr()),
            Some(PSID(sid.as_mut_ptr().cast())),
            &mut sid_len,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut domain_len,
            &mut kind,
        )
    };
    match found.map_err(os_error) {
        // SAFETY: the call succeeded, so the buffer holds a valid SID.
        Ok(()) => unsafe { sid_to_string(PSID(sid.as_mut_ptr().cast())) },
        // The virtual account of a service that is not registered yet may
        // not resolve by name, but its SID is derived from the name.
        Err(e) => match service_name_of(name) {
            Some(service) => virtual_account_sid(service),
            None => Err(e),
        },
    }
}

/// `name` in `NT SERVICE\name`.
fn service_name_of(account: &str) -> Option<&str> {
    let (authority, service) = account.split_once('\\')?;
    authority
        .eq_ignore_ascii_case("NT SERVICE")
        .then_some(service)
        .filter(|s| !s.is_empty())
}

fn virtual_account_sid(service: &str) -> io::Result<String> {
    let mut text = wide(service.as_ref())?;
    let bytes = u16::try_from(size_of_val(text.as_slice()))
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "the service name is too long"))?;
    let name = UNICODE_STRING {
        Length: bytes - 2,
        MaximumLength: bytes,
        Buffer: PWSTR(text.as_mut_ptr()),
    };
    let mut sid = [0u32; MAX_SID_U32];
    let mut sid_len = size_of_val(&sid) as u32;
    // SAFETY: `name` describes `text`, which outlives the call, and the
    // SID buffer is passed with its true size in bytes.
    unsafe { RtlCreateServiceSid(&name, Some(PSID(sid.as_mut_ptr().cast())), &mut sid_len) }
        .ok()
        .map_err(os_error)?;
    // SAFETY: the call succeeded, so the buffer holds a valid SID.
    unsafe { sid_to_string(PSID(sid.as_mut_ptr().cast())) }
}

#[cfg(test)]
#[path = "win_acl_sys_tests.rs"]
mod tests;
