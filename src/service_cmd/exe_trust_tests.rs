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

//! Unit tests for `service_cmd::exe_trust`.

use super::*;

#[test]
fn only_root_may_own_a_component() {
    assert_eq!(unix_component_verdict(0, 0, 0o100755, false), Ok(()));
    assert_eq!(unix_component_verdict(0, 1000, 0o40755, false), Ok(()));
    for macos in [false, true] {
        assert_eq!(
            unix_component_verdict(1000, 0, 0o100755, macos),
            Err("not owned by root")
        );
    }
}

#[test]
fn write_access_for_everyone_is_refused() {
    for mode in [0o40757, 0o41777, 0o41757] {
        assert_eq!(
            unix_component_verdict(0, 0, mode, false),
            Err("writable by every user")
        );
    }
}

#[test]
fn group_write_access_depends_on_the_group() {
    assert_eq!(unix_component_verdict(0, 0, 0o40775, false), Ok(()));
    for (gid, macos) in [(50, false), (50, true), (80, false)] {
        assert!(
            unix_component_verdict(0, gid, 0o40775, macos).is_err(),
            "gid {gid}, macos {macos}"
        );
    }
    // `/nix/store` is `root:nixbld` 1775. The bit means nothing on a file.
    assert_eq!(unix_component_verdict(0, 30000, 0o41775, false), Ok(()));
    assert!(unix_component_verdict(0, 30000, 0o101775, false).is_err());
    assert!(unix_component_verdict(1000, 30000, 0o41775, false).is_err());
    assert_eq!(unix_component_verdict(0, 80, 0o40775, true), Ok(()));
    assert!(unix_component_verdict(0, 80, 0o40777, true).is_err());
}

#[cfg(unix)]
mod on_unix {
    use super::*;
    use crate::common::test_env::make_group_writable;
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let exe = base.join("bin").join("all-smi");
        fs::create_dir(base.join("bin")).unwrap();
        fs::write(&exe, b"").unwrap();
        set_mode(&base.join("bin"), 0o755);
        set_mode(&exe, 0o755);
        (temp, base, exe)
    }

    #[test]
    fn an_executable_in_a_temporary_directory_is_refused() {
        let (_temp, _base, exe) = fixture();
        let error = check(&exe).unwrap_err();
        // For root, the first bad component is `/tmp` itself.
        let owner = exe.metadata().unwrap().uid();
        if owner != 0 {
            let expected = format!("{} is not owned by root", exe.display());
            assert_eq!(error, expected);
        }
    }

    #[test]
    fn every_directory_above_the_executable_counts() {
        let (_temp, base, exe) = fixture();
        if exe.metadata().unwrap().uid() != 0 {
            // Only root can create a tree that passes.
            assert!(check_below(&exe, Some(&base)).is_err());
            return;
        }
        assert_eq!(check_below(&exe, Some(&base)), Ok(()));
        let dir = base.join("bin");
        make_group_writable(&dir);
        let error = check_below(&exe, Some(&base)).unwrap_err();
        assert!(
            error.starts_with(&format!("{} is writable by a group", dir.display())),
            "{error}"
        );
    }

    #[test]
    fn the_root_directory_passes() {
        assert_eq!(check(Path::new("/")), Ok(()));
    }

    #[test]
    fn shell_words_survive_odd_paths() {
        assert_eq!(quoted(Path::new("/opt/a-b_1/x.y")), "/opt/a-b_1/x.y");
        assert_eq!(quoted(Path::new("/a b/it's")), r"'/a b/it'\''s'");
    }

    #[test]
    fn the_advice_is_a_command_that_leads_to_an_accepted_path() {
        let exe = Path::new("/no/such/dir/all-smi");
        let local = PathBuf::from("/no/such/bin");
        let advice = advice_with(exe, Some(local.clone()));
        assert!(
            advice.contains(
                "`sudo mkdir -p /no/such/bin && sudo install -m 0755 /no/such/dir/all-smi \
                 /no/such/bin/ && sudo /no/such/bin/all-smi service install`"
            ),
            "{advice}"
        );
        assert!(!advice.contains("chown"), "{advice}");

        // A file that is already there cannot be copied onto itself.
        let advice = advice_with(&local.join("all-smi"), Some(local));
        assert!(advice.contains("sudo chown 0:0"), "{advice}");

        let advice = advice_with(exe, None);
        assert!(!advice.contains("sudo"), "{advice}");
    }

    #[cfg(all(target_os = "linux", not(target_env = "musl")))]
    #[test]
    fn the_advice_takes_the_amd_companion_along() {
        let temp = tempfile::tempdir().unwrap();
        let companion = temp.path().join("liball_smi_amd.so");
        fs::write(&companion, b"").unwrap();
        let advice = advice_with(&temp.path().join("all-smi"), Some("/usr/local/bin".into()));
        assert!(advice.contains(&*companion.to_string_lossy()), "{advice}");
        assert!(advice.contains("AMD companion library"), "{advice}");
    }

    #[test]
    fn a_copy_is_proposed_only_where_it_would_pass() {
        assert_eq!(install_dir(|_| false), None);
        let first = install_dir(|_| true).unwrap();
        assert!(!first.to_string_lossy().ends_with('/'), "{first:?}");
        // The predicate sees a directory that exists.
        install_dir(|dir| {
            assert!(dir.is_dir(), "{dir:?}");
            false
        });
    }
}

#[cfg(windows)]
#[test]
fn a_program_that_ships_with_windows_passes() {
    let root = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap());
    assert_eq!(check(&root.join("System32").join("cmd.exe")), Ok(()));
    assert!(check(&root.join("no-such-program.exe")).is_err());
}
