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
//!
//! A temporary directory gives the account running the tests full control
//! of everything in it, which the code under test refuses. Each test
//! therefore sets the owner and permissions of what it checks.

use std::io::Write;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertStringSidToSidW,
    GetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    CheckTokenMembership, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID,
};
use windows::core::{BOOL, PCWSTR, PWSTR};

use super::sys::{
    LocalMem, descriptor_from_sddl, open_for_change, read_security, set_security, wide,
};
use super::verdict::{EntryKind, OwnerClass};
use super::*;
use crate::service_cmd::ServiceError;
use crate::service_cmd::scm_dirs::prepare_then_register;
use crate::utils::command::new_command;

const USERS_SID: &str = "S-1-5-32-545";
const READ: u32 = 0x1200a9;
const MODIFY: u32 = 0x1301bf;
const FULL: u32 = 0x1f01ff;

/// A directory as earlier releases left it: owned by Administrators, with
/// the entries a stock `%PROGRAMDATA%` hands down.
const LEGACY_DIR: &str = "O:BAG:SYD:(A;OICIID;FA;;;SY)(A;OICIID;FA;;;BA)(A;OICIIOID;GA;;;CO)\
                          (A;OICIID;0x1200a9;;;BU)(A;CIID;DCLCRPCR;;;BU)";
/// Owned by Administrators, but Users can modify it.
const USERS_MODIFY: &str = "O:BAG:SYD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;0x1301bf;;;BU)";

/// Print past the test harness, which hides the output of a passing test.
fn announce(message: &str) {
    let _ = writeln!(std::io::stdout(), "{message}");
}

fn elevated(test: &str) -> bool {
    let text = wide(SID_ADMINISTRATORS.as_ref()).unwrap();
    let mut sid = PSID::default();
    // SAFETY: `text` is NUL-terminated and `sid` is a live out-pointer.
    unsafe { ConvertStringSidToSidW(PCWSTR(text.as_ptr()), &mut sid) }.unwrap();
    let _guard = LocalMem(sid.0);
    let mut member = BOOL(0);
    // SAFETY: `sid` is valid until `_guard` drops.
    unsafe { CheckTokenMembership(None, sid, &mut member) }.unwrap();
    if !member.as_bool() {
        announce(&format!(
            "::warning::win_acl {test} NOT CHECKED: this host's test process is not elevated"
        ));
    }
    member.as_bool()
}

fn apply(path: &Path, sddl: &str) {
    let descriptor = descriptor_from_sddl(sddl).unwrap();
    set_security(&open_for_change(path).unwrap(), &descriptor)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
}

fn dir_with(path: PathBuf, sddl: &str) -> PathBuf {
    std::fs::create_dir(&path).unwrap();
    apply(&path, sddl);
    path
}

fn file_with(path: PathBuf, sddl: &str) -> PathBuf {
    std::fs::write(&path, "x").unwrap();
    apply(&path, sddl);
    path
}

/// The rights `sid` is allowed on `path` itself, or `None` without an entry.
fn rights(path: &Path, sid: &str) -> Option<u32> {
    read_security(path)
        .unwrap()
        .dacl
        .unwrap()
        .iter()
        .filter(|e| e.kind == EntryKind::Allow && !e.inherit_only && e.sid == sid)
        .map(|e| e.mask)
        .reduce(|a, b| a | b)
}

fn assert_secured(path: &Path, role: DirRole, account: Option<&str>) {
    let security = read_security(path).unwrap();
    assert_eq!(security.owner, OwnerClass::Administrators, "{security:?}");
    assert!(security.dacl_protected, "{security:?}");
    let count = security.dacl.as_ref().unwrap().len();
    assert_eq!(rights(path, SID_LOCAL_SYSTEM), Some(FULL), "{security:?}");
    assert_eq!(rights(path, SID_ADMINISTRATORS), Some(FULL), "{security:?}");
    let (users, own) = match role {
        DirRole::AppData => (Some(READ), READ),
        DirRole::Logs => (None, MODIFY),
    };
    assert_eq!(rights(path, USERS_SID), users, "{security:?}");
    if let Some(account) = account {
        assert_eq!(rights(path, account), Some(own), "{security:?}");
    }
    let expected = 2 + usize::from(users.is_some()) + usize::from(account.is_some());
    assert_eq!(count, expected, "{security:?}");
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

fn run(program: &str, args: &[&str]) {
    let out = new_command(program).args(args).output().unwrap();
    assert!(out.status.success(), "{program} {args:?}: {out:?}");
}

fn junction(link: &Path, target: &Path) {
    let (link, target) = (link.to_str().unwrap(), target.to_str().unwrap());
    run("cmd", &["/c", "mklink", "/J", link, target]);
}

#[test]
fn ensure_secure_dir_applies_a_protected_dacl() {
    if !elevated("ensure_secure_dir_applies_a_protected_dacl") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    for role in [DirRole::AppData, DirRole::Logs] {
        let dir = tmp.path().join(format!("{role:?}"));
        ensure_secure_dir(&dir, role, None).unwrap();
        assert_secured(&dir, role, None);
        verify_trusted(&dir).unwrap();
        // Running the install again, for another account, is not an error.
        ensure_secure_dir(&dir, role, Some(SID_LOCAL_SERVICE)).unwrap();
        assert_secured(&dir, role, Some(SID_LOCAL_SERVICE));
    }
}

#[test]
fn ensure_secure_dir_adopts_an_inheriting_directory() {
    if !elevated("ensure_secure_dir_adopts_an_inheriting_directory") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = dir_with(tmp.path().join("legacy"), LEGACY_DIR);
    let child = dir_with(dir.join("child"), LEGACY_DIR);
    assert!(!read_security(&dir).unwrap().dacl_protected);
    assert!(verify_trusted(&dir).is_err());
    let child_before = sddl_of(&child);

    ensure_secure_dir(&dir, DirRole::AppData, None).unwrap();

    assert_secured(&dir, DirRole::AppData, None);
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

    let err = ensure_secure_dir(&link, DirRole::Logs, None).unwrap_err();

    assert_eq!(err.raw_os_error(), None, "must be a refusal: {err}");
    assert!(err.to_string().contains("reparse point"), "{err}");
    assert!(verify_trusted(&link).is_err());
    assert!(prepare_dir_at_service_start(&link, DirRole::Logs, SID_LOCAL_SERVICE).is_err());
    assert_eq!(sddl_of(&target), before);
}

#[test]
fn ensure_secure_dir_refuses_a_junction_whose_target_is_missing() {
    if !elevated("ensure_secure_dir_refuses_a_junction_whose_target_is_missing") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("target");
    std::fs::create_dir(&target).unwrap();
    let link = tmp.path().join("link");
    junction(&link, &target);
    std::fs::remove_dir(&target).unwrap();

    assert!(ensure_secure_dir(&link, DirRole::Logs, None).is_err());
    assert!(read_security(&link).unwrap().is_reparse_point);
}

#[test]
fn a_directory_owned_by_an_ordinary_account_is_refused() {
    let own = process_account_sid().unwrap();
    if own == SID_LOCAL_SYSTEM {
        announce("::warning::win_acl foreign owner NOT CHECKED: running as LocalSystem");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = dir_with(
        tmp.path().join("planted"),
        &format!("O:{own}G:SYD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{own})"),
    );

    let err = ensure_secure_dir(&dir, DirRole::AppData, None).unwrap_err();
    assert_eq!(err.raw_os_error(), None, "must be a refusal: {err}");
    assert!(err.to_string().contains("/setowner"), "{err}");
    assert!(prepare_dir_at_service_start(&dir, DirRole::AppData, SID_LOCAL_SYSTEM).is_err());
}

#[test]
fn a_directory_whose_permissions_users_can_change_is_not_adopted() {
    if !elevated("a_directory_whose_permissions_users_can_change_is_not_adopted") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = dir_with(
        tmp.path().join("open"),
        "O:BAG:SYD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;BU)",
    );
    let err = ensure_secure_dir(&dir, DirRole::AppData, None).unwrap_err();
    assert!(err.to_string().contains(USERS_SID), "{err}");
}

#[test]
fn a_file_in_place_of_the_directory_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("all-smi");
    std::fs::write(&file, "").unwrap();
    let err = ensure_secure_dir(&file, DirRole::AppData, None).unwrap_err();
    assert_eq!(err.raw_os_error(), None, "{err}");
}

#[test]
fn modify_access_for_users_is_not_trusted() {
    if !elevated("modify_access_for_users_is_not_trusted") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = dir_with(tmp.path().join("dir"), USERS_MODIFY);
    let file = file_with(tmp.path().join("file"), USERS_MODIFY);
    for path in [&dir, &file] {
        let reason = verify_trusted(path).unwrap_err();
        assert!(reason.contains(USERS_SID), "{reason}");
    }
    let file = file_with(tmp.path().join("good"), &log_file_sddl(None));
    verify(&file, &Policy::file(None)).unwrap();
    std::fs::hard_link(&file, tmp.path().join("second")).unwrap();
    assert!(verify(&file, &Policy::file(None)).is_err());
}

#[test]
fn a_config_file_needs_a_trusted_directory_too() {
    if !elevated("a_config_file_needs_a_trusted_directory_too") {
        return;
    }
    assert!(process_is_elevated());
    let tmp = tempfile::tempdir().unwrap();
    let open_dir = dir_with(tmp.path().join("open"), LEGACY_DIR);
    let good_file = file_with(open_dir.join("config.toml"), &log_file_sddl(None));
    assert!(verify_config_file(&good_file).is_err());

    let dir = tmp.path().join("secured");
    ensure_secure_dir(&dir, DirRole::AppData, None).unwrap();
    let good_file = file_with(dir.join("config.toml"), &log_file_sddl(None));
    verify_config_file(&good_file).unwrap();
    let open_file = file_with(dir.join("open.toml"), USERS_MODIFY);
    let reason = verify_config_file(&open_file).unwrap_err();
    assert!(reason.contains(USERS_SID), "{reason}");
}

#[test]
fn service_start_creates_and_repairs_as_local_system_only() {
    if !elevated("service_start_creates_and_repairs_as_local_system_only") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let start = |path: &Path, role, own: &str| prepare_dir_at_service_start(path, role, own);

    let missing = tmp.path().join("missing");
    start(&missing, DirRole::AppData, SID_LOCAL_SYSTEM).unwrap();
    assert_secured(&missing, DirRole::AppData, None);

    let legacy = dir_with(tmp.path().join("legacy"), LEGACY_DIR);
    let reason = start(&legacy, DirRole::Logs, SID_LOCAL_SERVICE).unwrap_err();
    assert!(reason.contains("all-smi service install"), "{reason}");
    assert!(!read_security(&legacy).unwrap().dacl_protected);
    start(&legacy, DirRole::Logs, SID_LOCAL_SYSTEM).unwrap();
    assert_secured(&legacy, DirRole::Logs, None);

    // What `service install --service-user` prepares is used as it is.
    let prepared = tmp.path().join("prepared");
    ensure_secure_dir(&prepared, DirRole::Logs, Some(SID_LOCAL_SERVICE)).unwrap();
    start(&prepared, DirRole::Logs, SID_LOCAL_SERVICE).unwrap();
    assert_secured(&prepared, DirRole::Logs, Some(SID_LOCAL_SERVICE));
    assert!(start(&prepared, DirRole::Logs, SID_NETWORK_SERVICE).is_err());
    assert_secured(&prepared, DirRole::Logs, Some(SID_LOCAL_SERVICE));
}

#[test]
fn existing_log_files_are_taken_over_or_removed() {
    if !elevated("existing_log_files_are_taken_over_or_removed") {
        return;
    }
    let own = process_account_sid().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let logs = tmp.path().join("logs");
    ensure_secure_dir(&logs, DirRole::Logs, None).unwrap();
    let outside = tmp.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("kept.txt"), "x").unwrap();

    let good = file_with(logs.join("all-smi.2026-01-01.log"), USERS_MODIFY);
    let foreign_sddl = format!("O:{own}G:SYD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;{own})");
    let foreign = file_with(logs.join("all-smi.2026-01-02.log"), &foreign_sddl);
    let linked = logs.join("all-smi.2026-01-03.log");
    std::fs::hard_link(outside.join("kept.txt"), &linked).unwrap();
    let link = logs.join("all-smi.2026-01-04.log");
    junction(&link, &outside);
    let other = file_with(logs.join("notes.txt"), &foreign_sddl);

    let notes = secure_log_files(&logs, Some(SID_LOCAL_SERVICE), &[]);

    assert_eq!(rights(&good, SID_LOCAL_SERVICE), Some(MODIFY));
    assert_eq!(rights(&good, USERS_SID), None);
    let mut removed = vec![&linked, &link];
    if own == SID_LOCAL_SYSTEM {
        announce("::warning::win_acl foreign log file NOT CHECKED: running as LocalSystem");
    } else {
        removed.push(&foreign);
    }
    for path in &removed {
        assert!(std::fs::symlink_metadata(path).is_err(), "{notes:?}");
    }
    assert_eq!(notes.len(), removed.len(), "{notes:?}");
    assert!(outside.join("kept.txt").exists(), "the target must stay");
    assert!(other.exists(), "other names must stay");

    // Files of a listed account are kept.
    let kept = file_with(logs.join("all-smi.2026-01-05.log"), &foreign_sddl);
    let notes = secure_log_files(&logs, None, &[&own]);
    assert!(notes.is_empty(), "{notes:?}");
    assert_eq!(
        read_security(&kept).unwrap().owner,
        OwnerClass::Administrators
    );
}

#[test]
fn a_prepared_directory_carries_the_service_account() {
    if !elevated("a_prepared_directory_carries_the_service_account") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let app_dir = tmp.path().join("all-smi");
    let account = Some(r"NT AUTHORITY\LocalService");
    prepare_then_register(&app_dir, account, None, || Ok(())).unwrap();
    assert_secured(&app_dir, DirRole::AppData, Some(SID_LOCAL_SERVICE));
    let logs = app_dir.join("logs");
    assert_secured(&logs, DirRole::Logs, Some(SID_LOCAL_SERVICE));
}

#[test]
fn a_failed_registration_restores_the_previous_account() {
    if !elevated("a_failed_registration_restores_the_previous_account") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let app_dir = tmp.path().join("all-smi");
    let logs = app_dir.join("logs");
    let local = Some(r"NT AUTHORITY\LocalService");
    let network = Some(r"NT AUTHORITY\NetworkService");

    for (previous, sid) in [(None, None), (local, Some(SID_LOCAL_SERVICE))] {
        let err = prepare_then_register(&app_dir, network, previous, || {
            assert_secured(&logs, DirRole::Logs, Some(SID_NETWORK_SERVICE));
            Err::<(), _>(ServiceError::NotInstalled)
        })
        .unwrap_err();
        assert!(matches!(err, ServiceError::NotInstalled), "got {err:?}");
        assert_secured(&app_dir, DirRole::AppData, sid);
        assert_secured(&logs, DirRole::Logs, sid);
    }
}

/// Runs the commands `docs/services.md` gives for a WAL directory.
#[test]
fn the_documented_wal_directory_is_accepted() {
    if !elevated("the_documented_wal_directory_is_accepted") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("wal");
    std::fs::create_dir(&dir).unwrap();
    let path = dir.to_str().unwrap();
    // An entry given to the directory itself, which `/inheritance:r` keeps.
    run("icacls", &[path, "/grant", "*S-1-5-32-545:(OI)(CI)M"]);
    let before = sddl_of(&dir);
    run("icacls", &[path, "/setowner", "*S-1-5-32-544"]);
    run("icacls", &[path, "/reset"]);
    let reset = sddl_of(&dir);
    run(
        "icacls",
        &[
            path,
            "/inheritance:r",
            "/grant:r",
            "*S-1-5-18:(OI)(CI)F",
            "*S-1-5-32-544:(OI)(CI)F",
            "*S-1-5-19:(OI)(CI)M",
        ],
    );
    verify(&dir, &Policy::strict(Some(SID_LOCAL_SERVICE)))
        .unwrap_or_else(|r| panic!("{r}: {before} -> {reset} -> {}", sddl_of(&dir)));
    assert!(verify(&dir, &Policy::strict(None)).is_err());
}

#[test]
fn verify_trusted_accepts_system_files_and_rejects_a_missing_one() {
    let root = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
    verify_trusted(&root.join("System32").join("kernel32.dll")).unwrap();
    verify_trusted(&root.join("System32")).unwrap();
    assert!(verify_trusted(&root.join("all-smi-no-such-file")).is_err());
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
