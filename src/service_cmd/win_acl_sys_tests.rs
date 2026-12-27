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

//! Windows-only tests for the Win32 half of `win_acl` (issue #567).
//!
//! Handing a directory to Administrators needs an elevated token. The
//! GitHub-hosted runner has one; on a host that does not, those tests
//! announce on the real stdout that they checked nothing.

use std::io::Write;
use std::path::PathBuf;
use std::process::Command;

use super::super::{SID_ADMINISTRATORS, SID_TRUSTED_INSTALLER};
use super::*;
use windows::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW,
};

/// Print past the test harness, which hides the output of a passing test.
fn announce(message: &str) {
    let _ = writeln!(std::io::stdout(), "{message}");
}

fn elevated(test: &str) -> bool {
    let yes = token_holds(SID_ADMINISTRATORS);
    if !yes {
        announce(&format!(
            "::warning::win_acl {test} NOT CHECKED: this host's test process is not elevated"
        ));
    }
    yes
}

/// The owner and DACL of `path` as Windows renders them.
fn sddl_of(path: &Path) -> String {
    let name = wide(path.as_os_str()).unwrap();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `name` is NUL-terminated and the out-pointer is live.
    let status = unsafe {
        GetNamedSecurityInfoW(
            PCWSTR(name.as_ptr()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            None,
            None,
            None,
            None,
            &mut descriptor,
        )
    };
    assert_eq!(status, ERROR_SUCCESS, "{}", path.display());
    let _descriptor = LocalMem(descriptor.0);
    let mut text = PWSTR::null();
    // SAFETY: the descriptor is valid until its guard drops.
    unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut text,
            None,
        )
    }
    .unwrap();
    let _text = LocalMem(text.0.cast());
    // SAFETY: `text` is NUL-terminated and valid until its guard drops.
    unsafe { text.to_string() }.unwrap()
}

/// The access entries in `sddl` that apply to `trustee`.
fn entries_for<'a>(sddl: &'a str, trustee: &str) -> Vec<&'a str> {
    sddl.split(['(', ')'])
        .filter(|ace| ace.ends_with(&format!(";;;{trustee}")))
        .collect()
}

fn assert_secured(path: &Path, role: DirRole) {
    let sddl = sddl_of(path);
    let security = read_security(path).unwrap();
    assert_eq!(security.owner, OwnerClass::Administrators, "{sddl}");
    assert!(security.dacl_protected, "{sddl}");
    // `ID` marks an inherited entry.
    assert!(!sddl.contains("ID;"), "{sddl}");
    for trustee in ["SY", "BA"] {
        assert_eq!(
            entries_for(&sddl, trustee),
            [format!("A;OICI;FA;;;{trustee}")],
            "{sddl}"
        );
    }
    match role {
        DirRole::AppData => {
            assert_eq!(entries_for(&sddl, "BU"), ["A;OICI;0x1200a9;;;BU"], "{sddl}")
        }
        DirRole::Logs => assert!(entries_for(&sddl, "BU").is_empty(), "{sddl}"),
    }
}

fn set_owner(path: &Path, owner: &str) -> bool {
    Command::new("icacls")
        .arg(path)
        .args(["/setowner", owner])
        .output()
        .is_ok_and(|out| out.status.success())
}

fn junction(link: &Path, target: &Path) {
    let out = Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn ensure_secure_dir_applies_a_protected_dacl() {
    if !elevated("ensure_secure_dir_applies_a_protected_dacl") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    for role in [DirRole::AppData, DirRole::Logs] {
        let dir = tmp.path().join(format!("{role:?}"));
        ensure_secure_dir(&dir, &sddl_for(role, None)).unwrap();
        assert_secured(&dir, role);
        verify_trusted(&dir).unwrap();
        // Running the install again is not an error.
        ensure_secure_dir(&dir, &sddl_for(role, None)).unwrap();
        assert_secured(&dir, role);
    }
}

#[test]
fn ensure_secure_dir_adopts_an_inheriting_directory() {
    if !elevated("ensure_secure_dir_adopts_an_inheriting_directory") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("legacy");
    let child = dir.join("child");
    std::fs::create_dir_all(&child).unwrap();
    assert!(set_owner(&dir, &format!("*{SID_ADMINISTRATORS}")));
    assert!(!read_security(&dir).unwrap().dacl_protected);
    let child_before = sddl_of(&child);

    ensure_secure_dir(&dir, &sddl_for(DirRole::AppData, None)).unwrap();

    assert_secured(&dir, DirRole::AppData);
    assert_eq!(
        sddl_of(&child),
        child_before,
        "only the directory itself may be rewritten"
    );
}

#[test]
fn ensure_secure_dir_refuses_a_junction() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("target");
    std::fs::create_dir(&target).unwrap();
    let before = sddl_of(&target);
    let link = tmp.path().join("link");
    junction(&link, &target);

    let err = ensure_secure_dir(&link, &sddl_for(DirRole::Logs, None)).unwrap_err();

    assert_eq!(err.raw_os_error(), None, "must be a refusal: {err}");
    assert!(err.to_string().contains("reparse point"), "{err}");
    assert!(verify_trusted(&link).is_err());
    assert!(prepare_dir_at_service_start(&link, DirRole::Logs).is_err());
    assert_eq!(sddl_of(&target), before);
}

#[test]
fn a_directory_owned_by_an_ordinary_account_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("planted");
    std::fs::create_dir(&dir).unwrap();
    let account = std::env::var("USERNAME").unwrap_or_default();
    if !set_owner(&dir, &account) || verify_trusted(&dir).is_ok() {
        announce(&format!(
            "::warning::win_acl foreign owner NOT CHECKED: could not give a directory to \
             `{account}`"
        ));
        return;
    }

    let err = ensure_secure_dir(&dir, &sddl_for(DirRole::AppData, None)).unwrap_err();
    assert_eq!(err.raw_os_error(), None, "must be a refusal: {err}");
    assert!(err.to_string().contains("/setowner"), "{err}");
    assert!(prepare_dir_at_service_start(&dir, DirRole::AppData).is_err());
}

#[test]
fn a_file_in_place_of_the_directory_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("all-smi");
    std::fs::write(&file, "").unwrap();
    let err = ensure_secure_dir(&file, &sddl_for(DirRole::AppData, None)).unwrap_err();
    assert_eq!(err.raw_os_error(), None, "{err}");
}

#[test]
fn service_start_creates_a_missing_directory_and_keeps_a_protected_dacl() {
    if !elevated("service_start_creates_a_missing_directory_and_keeps_a_protected_dacl") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("missing");
    prepare_dir_at_service_start(&missing, DirRole::AppData).unwrap();
    assert_secured(&missing, DirRole::AppData);

    let adjusted = tmp.path().join("adjusted");
    ensure_secure_dir(&adjusted, &sddl_for(DirRole::Logs, Some("S-1-5-19"))).unwrap();
    let before = sddl_of(&adjusted);
    prepare_dir_at_service_start(&adjusted, DirRole::Logs).unwrap();
    assert_eq!(sddl_of(&adjusted), before);
}

#[test]
fn verify_trusted_accepts_a_system_file_and_rejects_a_missing_one() {
    let root = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
    verify_trusted(&root.join("System32").join("kernel32.dll")).unwrap();
    verify_trusted(&root.join("System32")).unwrap();
    assert!(verify_trusted(&root.join("all-smi-no-such-file")).is_err());
}

#[test]
fn service_accounts_resolve_to_sids() {
    assert_eq!(service_account_sid(None).unwrap(), None);
    for system in ["LocalSystem", r".\LocalSystem", r"NT AUTHORITY\SYSTEM"] {
        assert_eq!(service_account_sid(Some(system)).unwrap(), None, "{system}");
    }
    assert_eq!(
        service_account_sid(Some(r"NT AUTHORITY\LocalService")).unwrap(),
        Some("S-1-5-19".to_string())
    );
    let virtual_account = account_sid_string(r"NT SERVICE\all-smi").unwrap();
    assert!(
        virtual_account.starts_with("S-1-5-80-"),
        "{virtual_account}"
    );
    assert_eq!(
        virtual_account_sid("TrustedInstaller").unwrap(),
        SID_TRUSTED_INSTALLER
    );
    assert!(account_sid_string("all-smi-no-such-account").is_err());
}

/// Records what a directory gets when it is created under the ProgramData
/// root without a descriptor. Nothing is asserted about the result: it
/// depends on the host, and the service no longer relies on it.
#[test]
fn record_the_dacl_a_plain_directory_inherits_from_program_data() {
    let root = crate::common::paths::program_data_root();
    announce(&format!("{}: {}", root.display(), sddl_of(&root)));
    let probe = root.join(format!("all-smi-acl-probe-{}", std::process::id()));
    match std::fs::create_dir(&probe) {
        Ok(()) => {
            announce(&format!("plain subdirectory: {}", sddl_of(&probe)));
            std::fs::remove_dir(&probe).unwrap();
        }
        Err(e) => announce(&format!("could not create {}: {e}", probe.display())),
    }
}
