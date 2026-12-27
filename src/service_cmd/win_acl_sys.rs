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

//! Reading and replacing security descriptors through the Win32 API.

#![warn(dead_code)]

use std::ffi::{OsStr, c_void};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;

use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, GetAce,
    GetSecurityDescriptorControl, GetTokenInformation, INHERIT_ONLY_ACE,
    OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
    SetKernelObjectSecurity, TOKEN_ELEVATION, TOKEN_USER, TokenElevation, TokenUser,
};
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ACCESS_RIGHTS, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, GetFileInformationByHandle, READ_CONTROL, WRITE_DAC, WRITE_OWNER,
};
use windows::core::{PCWSTR, PWSTR};

use super::verdict::{
    AccessEntry, EntryKind, OwnerClass, Policy, Refusal, Security, trust_verdict,
};

/// A block the security APIs allocated with `LocalAlloc`.
pub(super) struct LocalMem(pub(super) *mut c_void);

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
/// code rather than the HRESULT wrapped around it. Any other kind of
/// status keeps its message only.
pub(super) fn os_error(err: windows::core::Error) -> io::Error {
    let hr = err.code().0 as u32;
    if hr & 0xFFFF_0000 == 0x8007_0000 {
        io::Error::from_raw_os_error((hr & 0xFFFF) as i32)
    } else {
        io::Error::other(err.message())
    }
}

/// NUL-terminated UTF-16, refusing an interior NUL that would silently
/// shorten the string.
pub(super) fn wide(text: &OsStr) -> io::Result<Vec<u16>> {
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
pub(super) unsafe fn sid_to_string(sid: PSID) -> io::Result<String> {
    let mut text = PWSTR::null();
    // SAFETY: `sid` is valid per this function's contract and `text` is a
    // live out-pointer.
    unsafe { ConvertSidToStringSidW(sid, &mut text) }.map_err(os_error)?;
    let _guard = LocalMem(text.0.cast());
    // SAFETY: on success `text` is a NUL-terminated string that lives
    // until `_guard` drops.
    unsafe { text.to_string() }.map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Parse SDDL. The guard owns the resulting descriptor.
pub(super) fn descriptor_from_sddl(sddl: &str) -> io::Result<LocalMem> {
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

/// Open a file or directory itself, never what a reparse point leads to.
fn open_no_follow(path: &Path, access: FILE_ACCESS_RIGHTS) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(access.0)
        .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .open(path)
}

/// Open `path` so that the same handle serves the check and the change.
pub(super) fn open_for_change(path: &Path) -> io::Result<File> {
    open_no_follow(
        path,
        READ_CONTROL | WRITE_DAC | WRITE_OWNER | FILE_READ_ATTRIBUTES,
    )
}

/// Read everything [`trust_verdict`] looks at from one handle.
pub(super) fn security_of(file: &File) -> io::Result<Security> {
    let handle = HANDLE(file.as_raw_handle());
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle is open for the duration of the call and `info`
    // is a live out-pointer.
    unsafe { GetFileInformationByHandle(handle, &mut info) }.map_err(os_error)?;

    let mut owner = PSID::default();
    let mut acl: *mut ACL = std::ptr::null_mut();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the handle is open with READ_CONTROL for the duration of the
    // call, and all out-pointers are live.
    let status = unsafe {
        GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            Some(&mut acl),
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
    let dacl = if acl.is_null() {
        None
    } else {
        // SAFETY: a non-null list points into the same descriptor.
        Some(unsafe { access_entries(acl) }?)
    };

    let mut control = 0u16;
    let mut revision = 0u32;
    // SAFETY: the descriptor is valid until `_guard` drops, and both
    // out-pointers are live.
    unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) }
        .map_err(os_error)?;

    Ok(Security {
        is_reparse_point: info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0,
        is_dir: info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0,
        links: info.nNumberOfLinks,
        owner,
        dacl,
        dacl_protected: control & SE_DACL_PROTECTED.0 != 0,
    })
}

/// # Safety
///
/// `acl` must point to a valid access control list.
unsafe fn access_entries(acl: *const ACL) -> io::Result<Vec<AccessEntry>> {
    // SAFETY: `acl` is valid per this function's contract.
    let count = unsafe { (*acl).AceCount };
    let mut entries = Vec::with_capacity(count.into());
    for index in 0..u32::from(count) {
        let mut ace: *mut c_void = std::ptr::null_mut();
        // SAFETY: `acl` is valid, `index` is within its count, and `ace`
        // is a live out-pointer.
        unsafe { GetAce(acl, index, &mut ace) }.map_err(os_error)?;
        // SAFETY: every entry starts with this header.
        let header = unsafe { *ace.cast::<ACE_HEADER>() };
        // The plain and the conditional (callback) entries share their
        // layout. A condition is ignored, which errs on the strict side.
        let kind = match header.AceType {
            0 | 9 => EntryKind::Allow,
            1 | 10 => EntryKind::Deny,
            _ => EntryKind::Unknown,
        };
        let (mask, sid) = if kind == EntryKind::Unknown {
            (0, String::new())
        } else {
            let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
            // SAFETY: these four types have the ACCESS_ALLOWED_ACE layout,
            // in which the SID starts at `SidStart`.
            unsafe {
                let sid = PSID((&raw mut (*ace).SidStart).cast());
                ((*ace).Mask, sid_to_string(sid)?)
            }
        };
        entries.push(AccessEntry {
            kind,
            inherit_only: u32::from(header.AceFlags) & INHERIT_ONLY_ACE.0 != 0,
            mask,
            sid,
        });
    }
    Ok(entries)
}

/// Read the facts about `path` without following a reparse point.
pub(super) fn read_security(path: &Path) -> io::Result<Security> {
    security_of(&open_no_follow(path, READ_CONTROL | FILE_READ_ATTRIBUTES)?)
}

/// Replace the owner and the DACL of an object opened with
/// [`open_for_change`]. Whether the new DACL is protected is part of the
/// descriptor. Nothing below a directory is touched.
pub(super) fn set_security(file: &File, descriptor: &LocalMem) -> io::Result<()> {
    // SAFETY: the handle is open for the duration of the call, and the
    // guard keeps the descriptor alive.
    unsafe {
        SetKernelObjectSecurity(
            HANDLE(file.as_raw_handle()),
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            PSECURITY_DESCRIPTOR(descriptor.0),
        )
    }
    .map_err(os_error)
}

/// Check `path`, and nothing above it, against `policy`.
pub fn verify(path: &Path, policy: &Policy) -> Result<(), Refusal> {
    let shown = path.display();
    let security = read_security(path).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => Refusal {
            problem: format!("{shown} does not exist"),
            remedy: "create it from an elevated prompt".to_string(),
        },
        _ => Refusal {
            problem: format!("could not read the owner and permissions of {shown}: {e}"),
            remedy: format!(
                "take it over with `takeown /F \"{shown}\" /A` from an elevated prompt, inspect \
                 it, then remove it"
            ),
        },
    })?;
    trust_verdict(path, &security, policy)
}

/// Check that `path` is not a reparse point, that LocalSystem,
/// Administrators (`S-1-5-32-544`), or TrustedInstaller owns it, and that
/// no other account can change it.
///
/// Works for files and directories. It looks at `path` only, not at its
/// ancestors, and a path that does not exist is an error.
pub fn verify_trusted(path: &Path) -> Result<(), String> {
    verify(path, &Policy::strict(None)).map_err(|refusal| refusal.to_string())
}

/// [`verify_trusted`] for a config file and the directory it is in.
pub fn verify_config_file(path: &Path) -> Result<(), String> {
    path.parent().map_or(Ok(()), verify_trusted)?;
    verify(path, &Policy::file(None)).map_err(|refusal| refusal.to_string())
}

/// Whether this process has administrator rights. Also `true` when that cannot
/// be found out, because callers then check more.
pub fn process_is_elevated() -> bool {
    // The pseudo handle `GetCurrentProcessToken()` returns, as below.
    let token = HANDLE(-4isize as *mut c_void);
    let mut elevation = TOKEN_ELEVATION::default();
    let mut length = 0u32;
    // SAFETY: the buffer is a TOKEN_ELEVATION, passed with its true size.
    let queried = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut length,
        )
    };
    queried.is_err() || elevation.TokenIsElevated != 0
}

/// The string SID of the account this process runs as.
pub fn process_account_sid() -> io::Result<String> {
    // The pseudo handle `GetCurrentProcessToken()` returns. It is an inline
    // function in the SDK headers, so there is no import to call.
    let token = HANDLE(-4isize as *mut c_void);
    // Room for the structure and the longest SID behind it, aligned for
    // the pointer inside.
    let mut buffer = [0u64; 16];
    let mut length = 0u32;
    // SAFETY: the buffer is passed with its true size in bytes.
    unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            size_of_val(&buffer) as u32,
            &mut length,
        )
    }
    .map_err(os_error)?;
    // SAFETY: the call succeeded, so the buffer holds a TOKEN_USER whose
    // SID points into the same buffer.
    unsafe { sid_to_string((*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid) }
}
