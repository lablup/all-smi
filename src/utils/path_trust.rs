//! Unit conversion utilities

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
//! Whether a path can be relied on by a process that may run as root.
//!
//! A library that all-smi loads, or a file it reads or writes, is only as
//! trustworthy as every directory above it: whoever can write to one of them
//! can put something else there. The rule here therefore covers the whole
//! path. It reads the owner and the mode bits, not POSIX or macOS ACLs.

use std::path::Path;

/// Appended to every refusal, so the message says what would be accepted.
#[cfg(unix)]
const ACCEPTED: &str = "every part of the path must belong to root or the user running all-smi \
                        and must not be writable by other users, or by a group other than gid 0";

/// Fail unless `canonical` and every directory above it are under the control
/// of root and the user running all-smi only.
///
/// Each component must be owned by uid 0 or the effective uid, must not be
/// writable by others (a sticky directory such as `/tmp` included), and must
/// not be group-writable unless its group is gid 0. The error names the
/// component and the reason.
///
/// The path must be absolute and without symbolic links. Check the result of
/// [`Path::canonicalize`], and then open that same path: the original one may
/// lead through a link that has changed since.
///
/// Targets other than Unix have no such modes, and every path is accepted.
#[cfg(unix)]
pub fn reject_untrusted_path(canonical: &Path) -> Result<(), String> {
    check_components(canonical, effective_uid(), None)
}

/// See the Unix version: here every path is accepted.
#[cfg(not(unix))]
pub fn reject_untrusted_path(_canonical: &Path) -> Result<(), String> {
    Ok(())
}

/// Whether the effective uid is 0. Always `false` on targets other than Unix.
pub fn running_as_root() -> bool {
    #[cfg(unix)]
    {
        effective_uid() == 0
    }
    #[cfg(not(unix))]
    {
        false
    }
}

#[cfg(unix)]
fn effective_uid() -> u32 {
    // SAFETY: `geteuid` takes no arguments, touches no memory of ours, and
    // cannot fail.
    unsafe { libc::geteuid() }
}

/// Check `path` and its ancestors, up to but not including `stop_at`.
/// Production code passes `None` and goes up to the root directory. Tests
/// cannot: their directories are below `/tmp`, which is refused.
#[cfg(unix)]
fn check_components(path: &Path, euid: u32, stop_at: Option<&Path>) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;

    if !path.is_absolute() {
        return Err(format!("{} is not an absolute path", path.display()));
    }
    for component in path
        .ancestors()
        .take_while(|component| Some(*component) != stop_at)
    {
        let metadata = component
            .symlink_metadata()
            .map_err(|error| format!("cannot inspect {}: {error}", component.display()))?;
        let verdict = if metadata.file_type().is_symlink() {
            Err("a symbolic link".to_string())
        } else {
            component_verdict(metadata.uid(), metadata.gid(), metadata.mode(), euid)
        };
        verdict.map_err(|reason| format!("{} is {reason}; {ACCEPTED}", component.display()))?;
    }
    Ok(())
}

/// The rule for one component, on plain numbers. The error completes
/// "`<path>` is".
#[cfg(unix)]
pub(crate) fn component_verdict(uid: u32, gid: u32, mode: u32, euid: u32) -> Result<(), String> {
    if uid != 0 && uid != euid {
        return Err(format!("owned by uid {uid}"));
    }
    if mode & 0o002 != 0 {
        return Err("world-writable".to_string());
    }
    if mode & 0o020 != 0 && gid != 0 {
        return Err(format!("group-writable by gid {gid}"));
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    use std::path::PathBuf;

    const ME: u32 = 1000;
    const OTHER: u32 = 1001;

    #[test]
    fn root_and_the_running_user_are_trusted_owners() {
        assert_eq!(component_verdict(0, 0, 0o100644, ME), Ok(()));
        assert_eq!(component_verdict(ME, ME, 0o40755, ME), Ok(()));
        assert_eq!(component_verdict(0, 0, 0o40755, 0), Ok(()));
    }

    #[test]
    fn a_foreign_owner_is_refused_whatever_the_mode() {
        for euid in [ME, 0] {
            let reason = component_verdict(OTHER, 0, 0o40700, euid).unwrap_err();
            assert_eq!(reason, format!("owned by uid {OTHER}"));
        }
    }

    #[test]
    fn write_access_for_others_is_refused_even_when_sticky() {
        for mode in [0o40757, 0o41777] {
            let reason = component_verdict(0, 0, mode, ME).unwrap_err();
            assert_eq!(reason, "world-writable");
        }
    }

    #[test]
    fn group_write_access_is_accepted_for_gid_0_only() {
        assert_eq!(component_verdict(0, 0, 0o40775, ME), Ok(()));
        // Debian's `/usr/local/lib` is `root:staff` 2775.
        let reason = component_verdict(0, 50, 0o42775, ME).unwrap_err();
        assert_eq!(reason, "group-writable by gid 50");
    }

    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    /// `<base>/dir/plugin.so`, with modes that do not depend on the umask.
    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let file = base.join("dir").join("plugin.so");
        fs::create_dir(base.join("dir")).unwrap();
        fs::write(&file, b"").unwrap();
        set_mode(&base.join("dir"), 0o755);
        set_mode(&file, 0o644);
        (temp, base, file)
    }

    #[test]
    fn every_component_below_the_base_is_checked() {
        let (_temp, base, file) = fixture();
        let dir = base.join("dir");
        let check = || check_components(&file, effective_uid(), Some(&base));
        assert_eq!(check(), Ok(()));

        for (path, mode) in [(&file, 0o646), (&dir, 0o1777)] {
            let before = path.metadata().unwrap().mode();
            set_mode(path, mode);
            let error = check().unwrap_err();
            assert!(
                error.starts_with(&format!("{} is world-writable; ", path.display())),
                "{error}"
            );
            set_mode(path, before);
        }

        // Seen by another account, the same tree has a foreign owner.
        let owner = file.metadata().unwrap().uid();
        let error = check_components(&file, owner + 1, Some(&base));
        assert_eq!(
            error.is_err(),
            owner != 0,
            "root is trusted by everyone: {error:?}"
        );
    }

    #[test]
    fn a_group_writable_directory_is_refused() {
        let (_temp, base, file) = fixture();
        let dir = base.join("dir");
        set_mode(&dir, 0o775);
        let gid = dir.metadata().unwrap().gid();

        let result = check_components(&file, effective_uid(), Some(&base));

        if gid == 0 {
            assert_eq!(result, Ok(()));
        } else {
            let error = result.unwrap_err();
            assert!(
                error.contains(&format!("{} is group-writable by gid {gid}", dir.display())),
                "{error}"
            );
            // The public function has no base to stop at.
            assert_eq!(reject_untrusted_path(&file), Err(error));
        }
    }

    #[test]
    fn the_public_check_goes_up_to_the_root_directory() {
        assert_eq!(reject_untrusted_path(Path::new("/")), Ok(()));
        let (_temp, base, file) = fixture();
        assert_eq!(
            check_components(&file, effective_uid(), Some(&base)),
            Ok(())
        );
        // The temporary directory itself is what makes this one fail.
        let above_base = check_components(&base, effective_uid(), None);
        assert_eq!(reject_untrusted_path(&file), above_base);
    }

    #[test]
    fn links_and_relative_paths_are_refused() {
        let (_temp, base, file) = fixture();
        let link = base.join("link.so");
        symlink(&file, &link).unwrap();
        let error = check_components(&link, effective_uid(), Some(&base)).unwrap_err();
        assert!(error.contains("is a symbolic link"), "{error}");
        assert!(reject_untrusted_path(Path::new("plugin.so")).is_err());
    }
}
