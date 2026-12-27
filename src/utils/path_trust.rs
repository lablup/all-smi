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

//! Whether a path can be relied on by a process that may run as root.
//!
//! A library that all-smi loads, or a file it reads or writes, is only as
//! trustworthy as every directory above it: whoever can write to one of them
//! can put something else there. The rule here therefore covers the whole
//! path. It reads the owner and the mode bits, not POSIX or macOS ACLs.

use std::path::{Path, PathBuf};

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
    let nobody = ProgramOwners::default();
    check_components(canonical, effective_uid(), &nobody, None)
}

/// See the Unix version: here every path is accepted.
#[cfg(not(unix))]
pub fn reject_untrusted_path(_canonical: &Path) -> Result<(), String> {
    Ok(())
}

/// [`reject_untrusted_path`] for a file that is installed together with the
/// running program: it also accepts the accounts in `owners`.
#[cfg(unix)]
pub fn reject_untrusted_companion(canonical: &Path, owners: &ProgramOwners) -> Result<(), String> {
    check_components(canonical, effective_uid(), owners, None)
}

/// See the Unix version: here every path is accepted.
#[cfg(not(unix))]
pub fn reject_untrusted_companion(
    _canonical: &Path,
    _owners: &ProgramOwners,
) -> Result<(), String> {
    Ok(())
}

/// The accounts that can replace the running program, because they own a part
/// of its path or have group write access to one.
///
/// Trusting them with a library next to the program gives them nothing new:
/// whoever can change the program already decides what it does. That is the
/// case for a Homebrew prefix or an archive unpacked in a home directory,
/// also when root runs the program.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProgramOwners {
    uids: Vec<u32>,
    gids: Vec<u32>,
    program: PathBuf,
}

impl ProgramOwners {
    /// The owners of the program at `executable`. If its path cannot be
    /// resolved or inspected, nobody.
    pub fn of(executable: &Path) -> Self {
        #[cfg(unix)]
        {
            executable
                .canonicalize()
                .and_then(|program| Self::collect(program, None))
                .unwrap_or_default()
        }
        #[cfg(not(unix))]
        {
            let _ = executable;
            Self::default()
        }
    }

    /// `stop_at` is for tests, as in [`check_components`].
    #[cfg(unix)]
    fn collect(program: PathBuf, stop_at: Option<&Path>) -> std::io::Result<Self> {
        use std::os::unix::fs::MetadataExt;

        let mut owners = Self::default();
        for component in components_below(&program, stop_at) {
            let metadata = component.symlink_metadata()?;
            owners.uids.push(metadata.uid());
            // In a sticky directory the group cannot replace the entries of
            // others, so it does not control the program.
            if metadata.mode() & 0o1020 == 0o020 {
                owners.gids.push(metadata.gid());
            }
        }
        owners.program = program;
        Ok(owners)
    }

    /// Whether `component_verdict` may be overruled for this component. Write
    /// access for everyone never is.
    #[cfg(unix)]
    fn cover(&self, component: &Path, uid: u32, gid: u32, mode: u32, euid: u32) -> bool {
        let owner = uid == 0 || uid == euid || self.uids.contains(&uid);
        let group = mode & 0o020 == 0
            || gid == 0
            || self.gids.contains(&gid)
            // A sticky directory above both, such as `/nix/store`.
            || (mode & 0o1000 != 0 && self.program.starts_with(component));
        owner && group && mode & 0o002 == 0
    }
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
pub(crate) fn effective_uid() -> u32 {
    // SAFETY: `geteuid` takes no arguments, touches no memory of ours, and
    // cannot fail.
    unsafe { libc::geteuid() }
}

/// `path` and its ancestors, up to but not including `stop_at`. Production
/// code passes `None` and goes up to the root directory. Tests cannot: their
/// directories are below `/tmp`, which is refused.
#[cfg(unix)]
fn components_below<'a>(
    path: &'a Path,
    stop_at: Option<&'a Path>,
) -> impl Iterator<Item = &'a Path> {
    path.ancestors()
        .take_while(move |component| Some(*component) != stop_at)
}

/// Check the [`components_below`] `stop_at`. `owners` are trusted in addition
/// to root and `euid`.
#[cfg(unix)]
fn check_components(
    path: &Path,
    euid: u32,
    owners: &ProgramOwners,
    stop_at: Option<&Path>,
) -> Result<(), String> {
    check_each_component(path, stop_at, |component, uid, gid, mode| {
        if owners.cover(component, uid, gid, mode, euid) {
            return Ok(());
        }
        component_verdict(uid, gid, mode, euid).map_err(|reason| format!("{reason}; {ACCEPTED}"))
    })
}

/// Apply `verdict` to the owner, group, and mode of the
/// [`components_below`] `stop_at`, starting with `path` itself. Its error
/// completes "`<component>` is". A symbolic link is always refused.
#[cfg(unix)]
pub(crate) fn check_each_component(
    path: &Path,
    stop_at: Option<&Path>,
    verdict: impl Fn(&Path, u32, u32, u32) -> Result<(), String>,
) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;

    if !path.is_absolute() {
        return Err(format!("{} is not an absolute path", path.display()));
    }
    for component in components_below(path, stop_at) {
        let metadata = component
            .symlink_metadata()
            .map_err(|error| format!("cannot inspect {}: {error}", component.display()))?;
        if metadata.file_type().is_symlink() {
            return Err(format!("{} is a symbolic link", component.display()));
        }
        verdict(component, metadata.uid(), metadata.gid(), metadata.mode())
            .map_err(|reason| format!("{} is {reason}", component.display()))?;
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
    use crate::common::test_env::make_group_writable;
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

    fn nobody() -> ProgramOwners {
        ProgramOwners::default()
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
        let check = || check_components(&file, effective_uid(), &nobody(), Some(&base));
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
        let error = check_components(&file, owner + 1, &nobody(), Some(&base));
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
        let gid = make_group_writable(&dir);

        let result = check_components(&file, effective_uid(), &nobody(), Some(&base));

        let error = result.unwrap_err();
        let expected = format!("{} is group-writable by gid {gid}", dir.display());
        assert!(error.contains(&expected), "{error}");
        // The public function has no base to stop at.
        assert_eq!(reject_untrusted_path(&file), Err(error));
    }

    /// `<base>/bin/all-smi` and `<base>/lib/all-smi/plugin.so`.
    fn installed() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let program = base.join("bin").join("all-smi");
        let plugin = base.join("lib").join("all-smi").join("plugin.so");
        for file in [&program, &plugin] {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, b"").unwrap();
            set_mode(file, 0o755);
        }
        for dir in ["bin", "lib", "lib/all-smi"] {
            set_mode(&base.join(dir), 0o755);
        }
        (temp, base, program, plugin)
    }

    /// Homebrew keeps its directories group-writable.
    #[test]
    fn a_companion_may_have_the_same_writable_group_as_the_program() {
        let (_temp, base, program, plugin) = installed();
        let lib = base.join("lib");
        let gid = make_group_writable(&lib);
        let owners = || ProgramOwners::collect(program.clone(), Some(&base)).unwrap();
        let check = |owners: &ProgramOwners| {
            check_components(&plugin, effective_uid(), owners, Some(&base))
        };

        // The group can change the library but not the program.
        let error = check(&owners()).unwrap_err();
        assert!(error.contains(&format!("gid {gid}")), "{error}");

        assert_eq!(make_group_writable(&base.join("bin")), gid);
        assert_eq!(check(&owners()), Ok(()));
        // Any other path keeps the strict rule.
        assert!(check(&nobody()).is_err());

        // A sticky directory does not let the group replace the program.
        set_mode(&base.join("bin"), 0o1775);
        assert!(check(&owners()).is_err());

        set_mode(&base.join("bin"), 0o775);
        set_mode(&lib, 0o777);
        let error = check(&owners()).unwrap_err();
        assert!(error.contains("is world-writable"), "{error}");
    }

    /// The rest needs two accounts, so it works on plain numbers.
    #[test]
    fn root_trusts_the_owner_of_the_program_it_runs() {
        let lib = Path::new("/home/me/lib");
        let mine = ProgramOwners {
            uids: vec![ME, 0],
            gids: vec![],
            program: "/home/me/all-smi".into(),
        };
        assert!(mine.cover(lib, ME, ME, 0o40755, 0));
        assert!(!mine.cover(lib, OTHER, OTHER, 0o40755, 0));
        assert!(!mine.cover(lib, ME, ME, 0o40775, 0));
        assert!(!mine.cover(lib, ME, 0, 0o40757, 0));

        let roots = ProgramOwners {
            uids: vec![0],
            gids: vec![0],
            program: "/usr/bin/all-smi".into(),
        };
        assert!(!roots.cover(lib, ME, ME, 0o40755, 0));
    }

    #[test]
    fn a_sticky_directory_is_covered_only_above_the_program() {
        let store = ProgramOwners {
            uids: vec![0],
            gids: vec![],
            program: "/nix/store/x/bin/all-smi".into(),
        };
        assert!(store.cover(Path::new("/nix/store"), 0, 30000, 0o41775, ME));
        assert!(!store.cover(Path::new("/nix/store/x/lib"), 0, 30000, 0o41775, ME));
        assert!(!store.cover(Path::new("/nix/store"), 0, 0, 0o41777, ME));
    }

    #[test]
    fn a_program_that_cannot_be_inspected_has_no_owners() {
        assert_eq!(ProgramOwners::of(Path::new("/no/such/program")), nobody());
    }

    #[test]
    fn the_public_check_goes_up_to_the_root_directory() {
        assert_eq!(reject_untrusted_path(Path::new("/")), Ok(()));
        let (_temp, base, file) = fixture();
        assert_eq!(
            check_components(&file, effective_uid(), &nobody(), Some(&base)),
            Ok(())
        );
        // The temporary directory itself is what makes this one fail.
        let above_base = check_components(&base, effective_uid(), &nobody(), None);
        assert_eq!(reject_untrusted_path(&file), above_base);
    }

    #[test]
    fn links_and_relative_paths_are_refused() {
        let (_temp, base, file) = fixture();
        let link = base.join("link.so");
        symlink(&file, &link).unwrap();
        let error = check_components(&link, effective_uid(), &nobody(), Some(&base)).unwrap_err();
        assert!(error.contains("is a symbolic link"), "{error}");
        assert!(reject_untrusted_path(Path::new("plugin.so")).is_err());
    }
}
