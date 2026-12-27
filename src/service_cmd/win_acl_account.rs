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

//! Resolving the account a service runs as to a SID.

#![warn(dead_code)]

use std::io;

use windows::Wdk::Storage::FileSystem::RtlCreateServiceSid;
use windows::Win32::Foundation::UNICODE_STRING;
use windows::Win32::Security::{LookupAccountNameW, PSID, SID_NAME_USE, SidTypeUser};
use windows::Win32::System::SystemInformation::{ComputerNameNetBIOS, GetComputerNameExW};
use windows::core::{PCWSTR, PWSTR};

use super::sys::{os_error, sid_to_string, wide};
use super::{SID_LOCAL_SYSTEM, builtin_account_sid, is_service_account};

/// `SECURITY_MAX_SID_SIZE` (68 bytes), in `u32` units so the buffer is
/// aligned for a `SID`.
const MAX_SID_U32: usize = 17;

/// Resolve the account a service runs as to the string SID that needs its
/// own access entry, or `None` for LocalSystem, which always has one.
pub fn service_account_sid(account: Option<&str>) -> io::Result<Option<String>> {
    let Some(account) = account else {
        return Ok(None);
    };
    let sid = account_sid_string(account)?;
    Ok((sid != SID_LOCAL_SYSTEM).then_some(sid))
}

/// Resolve the name of a single account to a string SID. A group is
/// refused, because its members would all get the service's access.
pub(super) fn account_sid_string(account: &str) -> io::Result<String> {
    if let Some(sid) = builtin_account_sid(account) {
        return Ok(sid.to_string());
    }
    let (sid, kind) = match account.split_once('\\') {
        // A virtual account does not resolve by name until its service is
        // registered, but its SID is derived from that name.
        Some((authority, service)) if authority.eq_ignore_ascii_case("NT SERVICE") => {
            return virtual_account_sid(service);
        }
        // The Service Control Manager's spelling of a local account. The
        // bare name could match a domain account instead.
        Some((".", name)) => lookup_account(&format!(r"{}\{name}", computer_name()?))?,
        _ => lookup_account(account)?,
    };
    // The localized names of the built-in accounts end up here too.
    if kind == SidTypeUser || is_service_account(&sid) {
        Ok(sid)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "it is a group or a domain, not an account",
        ))
    }
}

fn lookup_account(name: &str) -> io::Result<(String, SID_NAME_USE)> {
    let text = wide(name.as_ref())?;
    let mut sid = [0u32; MAX_SID_U32];
    let mut sid_len = size_of_val(&sid) as u32;
    let mut domain = [0u16; 256];
    let mut domain_len = domain.len() as u32;
    let mut kind = SID_NAME_USE::default();
    // SAFETY: `text` is NUL-terminated, and each buffer is passed with its
    // true size (bytes for the SID, characters for the domain).
    unsafe {
        LookupAccountNameW(
            PCWSTR::null(),
            PCWSTR(text.as_ptr()),
            Some(PSID(sid.as_mut_ptr().cast())),
            &mut sid_len,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut domain_len,
            &mut kind,
        )
    }
    .map_err(os_error)?;
    // SAFETY: the call succeeded, so the buffer holds a valid SID.
    let sid = unsafe { sid_to_string(PSID(sid.as_mut_ptr().cast())) }?;
    Ok((sid, kind))
}

fn computer_name() -> io::Result<String> {
    let mut buffer = [0u16; 256];
    let mut length = buffer.len() as u32;
    // SAFETY: the buffer is passed with its true size in characters.
    unsafe {
        GetComputerNameExW(
            ComputerNameNetBIOS,
            Some(PWSTR(buffer.as_mut_ptr())),
            &mut length,
        )
    }
    .map_err(os_error)?;
    // On success the length does not count the terminating NUL.
    let name = buffer.get(..length as usize).unwrap_or_default();
    Ok(String::from_utf16_lossy(name))
}

/// The SID of `NT SERVICE\<service>`.
pub(super) fn virtual_account_sid(service: &str) -> io::Result<String> {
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
mod tests {
    use super::super::{SID_LOCAL_SERVICE, SID_TRUSTED_INSTALLER, process_account_sid};
    use super::*;

    #[test]
    fn service_accounts_resolve_to_sids() {
        assert_eq!(service_account_sid(None).unwrap(), None);
        assert_eq!(service_account_sid(Some("LocalSystem")).unwrap(), None);
        assert_eq!(
            service_account_sid(Some(r"NT AUTHORITY\LocalService")).unwrap(),
            Some(SID_LOCAL_SERVICE.to_string())
        );
        let virtual_account = account_sid_string(r"NT SERVICE\all-smi").unwrap();
        assert!(is_service_account(&virtual_account), "{virtual_account}");
        assert_eq!(
            virtual_account_sid("TrustedInstaller").unwrap(),
            SID_TRUSTED_INSTALLER
        );
        for refused in [
            "all-smi-no-such-account",
            r".\all-smi-no-such-account",
            "Everyone",
            r"BUILTIN\Administrators",
            r"BUILTIN\Users",
        ] {
            assert!(account_sid_string(refused).is_err(), "{refused}");
        }

        // `.\name` is the local account of that name.
        let var = |name| std::env::var(name).unwrap_or_default();
        if !var("USERNAME").is_empty()
            && var("USERDOMAIN").eq_ignore_ascii_case(&var("COMPUTERNAME"))
        {
            assert_eq!(
                account_sid_string(&format!(r".\{}", var("USERNAME"))).unwrap(),
                process_account_sid().unwrap()
            );
        }
    }
}
