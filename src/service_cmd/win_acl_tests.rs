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

//! Tests for the pure half of `win_acl`, which run on every platform
//! (issue #567).

use super::verdict::{
    AccessEntry, CHANGE_CONTENT, CHANGE_PERMISSIONS, EntryKind, OwnerClass, Security, trust_verdict,
};
use super::*;

const USER_SID: &str = "S-1-5-21-1-2-3-1001";
const USERS_SID: &str = "S-1-5-32-545";
const READ: u32 = 0x1200a9;
const MODIFY: u32 = 0x1301bf;
const FULL: u32 = 0x1f01ff;
/// What `%PROGRAMDATA%` hands down to Users: add files and subdirectories,
/// write attributes.
const ADD: u32 = 0x116;

fn entry(kind: EntryKind, mask: u32, sid: &str) -> AccessEntry {
    AccessEntry {
        kind,
        inherit_only: false,
        mask,
        sid: sid.to_string(),
    }
}

fn allow(mask: u32, sid: &str) -> AccessEntry {
    entry(EntryKind::Allow, mask, sid)
}

/// An Administrators-owned file that the system and Administrators
/// control, plus `extra`.
fn secured(extra: Vec<AccessEntry>) -> Security {
    let mut dacl = vec![
        allow(FULL, SID_LOCAL_SYSTEM),
        allow(FULL, SID_ADMINISTRATORS),
        allow(FULL, SID_TRUSTED_INSTALLER),
    ];
    dacl.extend(extra);
    Security {
        is_reparse_point: false,
        is_dir: false,
        links: 1,
        owner: OwnerClass::Administrators,
        dacl: Some(dacl),
        dacl_protected: true,
    }
}

fn judge(security: &Security, policy: Policy) -> Result<(), String> {
    trust_verdict(Path::new("config.toml"), security, &policy).map_err(|r| r.to_string())
}

#[test]
fn sddl_for_app_data_is_protected_and_read_only_for_users() {
    assert_eq!(
        sddl_for(DirRole::AppData, None),
        "O:BAG:SYD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)"
    );
    assert_eq!(
        sddl_for(DirRole::AppData, Some("S-1-5-19")),
        "O:BAG:SYD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)\
         (A;OICI;0x1200a9;;;S-1-5-19)"
    );
}

#[test]
fn sddl_for_logs_has_no_users_entry_and_grants_modify_to_the_service_sid() {
    assert_eq!(
        sddl_for(DirRole::Logs, None),
        "O:BAG:SYD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"
    );
    assert_eq!(
        sddl_for(DirRole::Logs, Some("S-1-5-19")),
        "O:BAG:SYD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1301bf;;;S-1-5-19)"
    );
}

#[test]
fn owner_class_recognises_exactly_the_three_trusted_sids() {
    assert_eq!(OwnerClass::from_sid("S-1-5-18"), OwnerClass::System);
    assert_eq!(
        OwnerClass::from_sid("S-1-5-32-544"),
        OwnerClass::Administrators
    );
    assert_eq!(
        OwnerClass::from_sid(SID_TRUSTED_INSTALLER),
        OwnerClass::TrustedInstaller
    );
    // Users, Everyone, and an ordinary account.
    for sid in ["S-1-5-32-545", "S-1-1-0", USER_SID, ""] {
        assert_eq!(OwnerClass::from_sid(sid), OwnerClass::Other(sid.into()));
    }
}

#[test]
fn trust_verdict_rejects_other_owners_and_reparse_points() {
    let strict = Policy::strict(None);
    for owner in [
        OwnerClass::System,
        OwnerClass::Administrators,
        OwnerClass::TrustedInstaller,
    ] {
        let mut security = secured(vec![]);
        security.owner = owner;
        assert_eq!(judge(&security, strict), Ok(()));
        security.is_reparse_point = true;
        let reason = judge(&security, strict).unwrap_err();
        assert!(reason.contains("config.toml"), "{reason}");
        assert!(reason.contains("reparse point"), "{reason}");
    }

    let mut security = secured(vec![]);
    security.owner = OwnerClass::Other(USER_SID.to_string());
    let reason = judge(&security, strict).unwrap_err();
    assert!(reason.contains(USER_SID), "{reason}");
    assert!(
        reason.contains(r#"icacls "config.toml" /setowner *S-1-5-32-544"#),
        "{reason}"
    );
    assert!(
        reason.contains(r#"icacls "config.toml" /reset"#),
        "{reason}"
    );
    assert!(!reason.contains("service install"), "{reason}");

    security.is_dir = true;
    let reason = judge(&security, strict).unwrap_err();
    assert!(reason.contains("service install"), "{reason}");
    security.is_reparse_point = true;
    assert!(judge(&security, strict).is_err());
}

#[test]
fn trust_verdict_rejects_anyone_else_who_can_make_changes() {
    let strict = Policy::strict(None);
    assert_eq!(
        judge(&secured(vec![allow(READ, USERS_SID)]), strict),
        Ok(())
    );
    // Every right on its own.
    for bit in (0..32).map(|n| 1u32 << n) {
        let security = secured(vec![allow(bit, USERS_SID)]);
        assert_eq!(
            judge(&security, strict).is_err(),
            CHANGE_CONTENT & bit != 0,
            "right {bit:#x}"
        );
    }
    for bit in [
        0x2,
        0x4,
        0x40,
        0x100,
        0x1_0000,
        0x4_0000,
        0x8_0000,
        0x1000_0000,
        0x4000_0000,
    ] {
        assert_ne!(CHANGE_CONTENT & bit, 0, "right {bit:#x}");
    }

    let reason = judge(&secured(vec![allow(MODIFY, USERS_SID)]), strict).unwrap_err();
    assert!(reason.contains(USERS_SID), "{reason}");

    // A deny entry grants nothing, and does not excuse an allow entry.
    assert_eq!(
        judge(
            &secured(vec![entry(EntryKind::Deny, FULL, USERS_SID)]),
            strict
        ),
        Ok(())
    );
    // Children only, or a placeholder no token carries.
    let mut inherit_only = allow(FULL, USERS_SID);
    inherit_only.inherit_only = true;
    assert_eq!(judge(&secured(vec![inherit_only]), strict), Ok(()));
    assert_eq!(
        judge(&secured(vec![allow(FULL, "S-1-3-0")]), strict),
        Ok(())
    );

    assert!(judge(&secured(vec![entry(EntryKind::Unknown, 0, "")]), strict).is_err());
    let mut no_list = secured(vec![]);
    no_list.dacl = None;
    assert!(judge(&no_list, strict).is_err());
    // An empty list grants nothing to anyone.
    no_list.dacl = Some(vec![]);
    assert_eq!(judge(&no_list, strict), Ok(()));
}

#[test]
fn trust_verdict_lets_only_the_given_account_write() {
    let security = secured(vec![allow(MODIFY, SID_LOCAL_SERVICE)]);
    assert!(judge(&security, Policy::strict(None)).is_err());
    assert!(judge(&security, Policy::strict(Some(SID_NETWORK_SERVICE))).is_err());
    assert_eq!(
        judge(&security, Policy::strict(Some(SID_LOCAL_SERVICE))),
        Ok(())
    );
}

#[test]
fn trust_verdict_adopts_a_directory_that_still_has_the_inherited_permissions() {
    let mut legacy = secured(vec![allow(READ, USERS_SID), allow(ADD, USERS_SID)]);
    legacy.is_dir = true;
    legacy.dacl_protected = false;
    assert!(judge(&legacy, Policy::strict(None)).is_err());
    assert_eq!(judge(&legacy, Policy::adoption()), Ok(()));

    // Whoever can change the permissions could undo the repair.
    for bit in [0x4_0000, 0x8_0000, 0x1000_0000] {
        assert_ne!(CHANGE_PERMISSIONS & bit, 0);
        let security = secured(vec![allow(bit, USERS_SID)]);
        assert!(judge(&security, Policy::adoption()).is_err(), "{bit:#x}");
    }
}

/// The permissions of `C:\`: every user may create directories in it.
#[test]
fn trust_verdict_lets_users_add_to_a_directory_further_up() {
    const USERS: &str = "S-1-5-11";
    const ADD_SUBDIRECTORY: u32 = 0x4;
    const DELETE: u32 = 0x1_0000;
    let drive = Path::new("/");
    let folder = Path::new("/tools");

    let root = secured(vec![allow(ADD_SUBDIRECTORY, USERS)]);
    assert!(judge(&root, Policy::strict(None)).is_err());
    assert_eq!(judge(&root, Policy::ancestor(drive)), Ok(()));
    assert_eq!(judge(&root, Policy::ancestor(folder)), Ok(()));

    // Delete child, change permissions, take ownership, full control.
    for bit in [0x40, 0x4_0000, 0x8_0000, 0x1000_0000] {
        let security = secured(vec![allow(bit, USERS)]);
        for path in [drive, folder] {
            assert!(
                judge(&security, Policy::ancestor(path)).is_err(),
                "{bit:#x}"
            );
        }
    }

    // A volume's root directory cannot be deleted.
    let deletable = secured(vec![allow(DELETE, USERS)]);
    assert!(judge(&deletable, Policy::ancestor(folder)).is_err());
    assert_eq!(judge(&deletable, Policy::ancestor(drive)), Ok(()));

    let foreign = Security {
        owner: OwnerClass::from_sid(USERS),
        ..secured(Vec::new())
    };
    assert!(judge(&foreign, Policy::ancestor(folder)).is_err());
}

#[test]
fn trust_verdict_wants_a_regular_file_with_one_name() {
    let policy = Policy::file(Some(SID_LOCAL_SERVICE));
    let mut security = secured(vec![]);
    assert_eq!(judge(&security, policy), Ok(()));
    security.links = 2;
    assert!(judge(&security, policy).is_err());
    // System files are hard-linked, so only the file policy looks at that.
    assert_eq!(judge(&security, Policy::strict(None)), Ok(()));
    security.links = 1;
    security.is_dir = true;
    assert!(judge(&security, policy).is_err());

    // The service's own account may own its file, but not a directory.
    let mut own = secured(vec![]);
    own.owner = OwnerClass::Other(SID_LOCAL_SERVICE.to_string());
    assert_eq!(judge(&own, policy), Ok(()));
    assert!(judge(&own, Policy::file(None)).is_err());
    assert!(judge(&own, Policy::strict(Some(SID_LOCAL_SERVICE))).is_err());
}

#[test]
fn log_file_sddl_matches_what_the_logs_directory_hands_down() {
    assert_eq!(log_file_sddl(None), "O:BAG:SYD:PAI(A;;FA;;;SY)(A;;FA;;;BA)");
    assert_eq!(
        log_file_sddl(Some("S-1-5-19")),
        sddl_for(DirRole::Logs, Some("S-1-5-19")).replace("OICI", "")
    );
}

#[test]
fn only_the_names_the_appender_uses_are_log_files() {
    for name in ["all-smi.2026-12-27.log", "ALL-SMI.2026-12-27.LOG"] {
        assert!(is_log_file_name(name), "{name}");
    }
    for name in [
        "all-smi.log",
        "all-smi..log",
        "all-smi-old.2026-12-27.log",
        "all-smi.2026-12-27.log.bak",
        "config.toml",
        "",
    ] {
        assert!(!is_log_file_name(name), "{name}");
    }
}

#[test]
fn built_in_service_accounts_are_known_by_name() {
    for (name, sid) in [
        ("LocalSystem", SID_LOCAL_SYSTEM),
        (r".\LocalSystem", SID_LOCAL_SYSTEM),
        (r"NT AUTHORITY\SYSTEM", SID_LOCAL_SYSTEM),
        (r"nt authority\localservice", SID_LOCAL_SERVICE),
        (r"NT AUTHORITY\LOCAL SERVICE", SID_LOCAL_SERVICE),
        ("LocalService", SID_LOCAL_SERVICE),
        (r"NT AUTHORITY\NetworkService", SID_NETWORK_SERVICE),
        (r"NT Authority\Network Service", SID_NETWORK_SERVICE),
    ] {
        assert_eq!(builtin_account_sid(name), Some(sid), "{name}");
        assert!(is_service_account(sid));
    }
    for name in [
        "",
        "SYSTEM",
        r".\LocalService",
        r"EXAMPLE\LocalSystem",
        r"NT AUTHORITY\Authenticated Users",
        r"NT SERVICE\all-smi",
        "alice",
    ] {
        assert_eq!(builtin_account_sid(name), None, "{name}");
    }
    assert!(is_service_account(SID_TRUSTED_INSTALLER));
    assert!(!is_service_account(USER_SID));
    assert!(!is_service_account(USERS_SID));
}

#[test]
fn confine_wal_path_keeps_only_a_trusted_file_in_a_trusted_directory() {
    let dir = tempfile::tempdir().unwrap();
    let text = |path: std::path::PathBuf| Some(path.to_string_lossy().into_owned());
    let file = dir.path().join("wal.bin");
    let inside = text(file.clone());
    let missing = text(dir.path().join("missing").join("wal.bin"));

    let parent = |path: &Path| path == dir.path();
    assert_eq!(
        confine_wal_path(inside.clone(), parent, |path| path == file),
        inside
    );
    assert_eq!(confine_wal_path(inside.clone(), parent, |_| false), None);
    assert_eq!(confine_wal_path(inside, |_| false, |_| true), None);
    assert_eq!(confine_wal_path(missing, Path::is_dir, |_| true), None);
    assert_eq!(confine_wal_path(None, |_| true, |_| true), None);
}

#[test]
fn confine_wal_path_checks_the_expanded_path() {
    let Some(home) = ::dirs::home_dir() else {
        return;
    };
    let configured = Some("~/wal.bin".to_string());
    assert_eq!(
        confine_wal_path(
            configured.clone(),
            |parent| parent == home,
            |file| file == home.join("wal.bin")
        ),
        configured
    );
}
