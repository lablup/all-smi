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

use super::*;

const USER_SID: &str = "S-1-5-21-1-2-3-1001";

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
    let path = Path::new("config.toml");
    for owner in [
        OwnerClass::System,
        OwnerClass::Administrators,
        OwnerClass::TrustedInstaller,
    ] {
        assert_eq!(trust_verdict(path, false, owner.clone()), Ok(()));
        let reason = trust_verdict(path, true, owner).unwrap_err();
        assert!(reason.contains("config.toml"), "{reason}");
        assert!(reason.contains("reparse point"), "{reason}");
    }

    let other = OwnerClass::Other(USER_SID.to_string());
    let reason = trust_verdict(path, false, other.clone()).unwrap_err();
    assert!(reason.contains("config.toml"), "{reason}");
    assert!(reason.contains(USER_SID), "{reason}");
    assert!(
        reason.contains(r#"icacls "config.toml" /setowner *S-1-5-32-544"#),
        "{reason}"
    );
    assert!(trust_verdict(path, true, other).is_err());
}

#[test]
fn confine_wal_path_keeps_only_a_path_in_a_trusted_directory() {
    let dir = tempfile::tempdir().unwrap();
    let inside = dir.path().join("wal.bin").to_string_lossy().into_owned();
    let missing = dir
        .path()
        .join("missing")
        .join("wal.bin")
        .to_string_lossy()
        .into_owned();

    let trusted = |parent: &Path| parent == dir.path();
    assert_eq!(
        confine_wal_path(Some(inside.clone()), trusted),
        Some(inside.clone())
    );
    assert_eq!(confine_wal_path(Some(missing), Path::is_dir), None);
    assert_eq!(confine_wal_path(Some(inside), |_| false), None);
    assert_eq!(confine_wal_path(None, |_| true), None);
}

#[test]
fn confine_wal_path_checks_the_expanded_parent() {
    let Some(home) = dirs::home_dir() else {
        return;
    };
    let configured = Some("~/wal.bin".to_string());
    assert_eq!(
        confine_wal_path(configured.clone(), |parent| parent == home),
        configured
    );
}
