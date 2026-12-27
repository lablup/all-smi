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

//! Shared secure file writer (`O_NOFOLLOW` + `0o600`).
//!
//! Consolidates the symlink-hardening + restrictive-mode pattern used by
//! the snapshot writer (`src/snapshot/mod.rs::write_output_atomic`) and
//! the record writer (`src/record/writer.rs::open_secure`). Issue #192
//! adds a third caller — `all-smi config init` — and calls for a shared
//! helper to prevent future divergence.
//!
//! File entry points:
//!
//! * [`create_new_secure`] — opens a freshly-created file with
//!   `create_new(true)` so the call fails if the path already exists
//!   (avoids clobbering an unrelated file or following an attacker-
//!   planted symlink). The concrete hardening flags (`O_NOFOLLOW` on
//!   Unix, `share_mode(0)` on Windows) match the existing record writer.
//! * [`write_atomic_secure`] — writes content to a sibling `.tmp` file
//!   using the hardening flags above, `sync_all`-s it, then renames it
//!   over the final path. Callers get atomicity *and* the hardening at
//!   the cost of one extra inode briefly existing. Used by `config init`
//!   in `--force` mode to safely replace an existing config file.
//!
//! Those protect the last component of a path. For state files in the cache
//! directory, [`ensure_trusted_dir`] and [`create_trusted_dir`] check the
//! directory too, and return the path to open the file under.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::utils::path_trust::{reject_untrusted_path, running_as_root};

/// Open a brand-new file at `path`, refusing to follow symlinks and
/// refusing to clobber an existing file. Matches the hardening used by
/// `record::writer::open_secure` and `snapshot::write_output_atomic`.
///
/// * Unix: `O_NOFOLLOW | O_CREAT | O_EXCL | O_WRONLY`, mode `0o600`.
/// * Windows: exclusive `share_mode(0)` + `create_new`.
/// * Other targets: plain `create_new`, best effort.
///
/// Returns a writable `File`; the caller owns flush/close discipline.
pub fn create_new_secure(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(path)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .open(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        OpenOptions::new().write(true).create_new(true).open(path)
    }
}

/// Write `contents` to `final_path` atomically with hardened flags.
///
/// Behaviour mirrors `snapshot::write_output_atomic`:
/// 1. Pick a sibling `.tmp` path (with numeric suffix to avoid collisions).
/// 2. Open it with `O_NOFOLLOW` + `0o600` (Unix) or exclusive share mode
///    (Windows).
/// 3. Write the full contents, `sync_all()`.
/// 4. `fs::rename` onto `final_path`.
///
/// Unlike [`create_new_secure`], this entry point accepts an existing
/// `final_path`; the rename replaces it. Used by `config init --force`.
pub fn write_atomic_secure(final_path: &Path, contents: &[u8]) -> io::Result<()> {
    let tmp_path = pick_tmp_path(final_path);

    let file_result = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .custom_flags(libc::O_NOFOLLOW)
                .mode(0o600)
                .open(&tmp_path)
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .share_mode(0)
                .open(&tmp_path)
        }
        #[cfg(not(any(unix, windows)))]
        {
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp_path)
        }
    };

    let mut file = file_result?;

    if let Err(e) = file.write_all(contents) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    if let Err(e) = file.sync_all() {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    drop(file);

    if let Err(e) = fs::rename(&tmp_path, final_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    Ok(())
}

/// Pick a temp-file path next to `final_path`. Starts with `<path>.tmp`
/// and appends a numeric suffix when that name is already taken, up to
/// 64 attempts, to reduce collision risk when multiple invocations
/// target the same directory concurrently.
fn pick_tmp_path(final_path: &Path) -> PathBuf {
    let base = {
        let mut p = final_path.as_os_str().to_os_string();
        p.push(".tmp");
        PathBuf::from(p)
    };
    if !base.exists() {
        return base;
    }
    for i in 1..=64 {
        let mut p = final_path.as_os_str().to_os_string();
        p.push(format!(".tmp.{i}"));
        let candidate = PathBuf::from(p);
        if !candidate.exists() {
            return candidate;
        }
    }
    base
}

type TrustCheck<'a> = dyn Fn(&Path) -> Result<(), String> + 'a;

/// The check a directory has to pass: only a process running as root has
/// something to lose to the owner of the directory.
fn required_check(is_root: bool) -> Option<&'static TrustCheck<'static>> {
    is_root.then_some(&reject_untrusted_path)
}

/// The error of [`ensure_trusted_dir`] and [`create_trusted_dir`] for a
/// directory that they refuse, as opposed to one they cannot access. Find it
/// with [`DirRefused::in_error`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirRefused {
    pub reason: String,
    /// The directory is a symbolic link, rather than one that another user
    /// controls.
    pub is_symlink: bool,
}

impl DirRefused {
    pub fn in_error(error: &io::Error) -> Option<&Self> {
        error.get_ref()?.downcast_ref()
    }
}

impl std::fmt::Display for DirRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for DirRefused {}

impl From<DirRefused> for io::Error {
    fn from(refused: DirRefused) -> Self {
        io::Error::new(io::ErrorKind::PermissionDenied, refused)
    }
}

/// Fail unless state files may be kept in the existing directory `dir`.
///
/// It must not be a symbolic link. For root, it must also pass
/// [`reject_untrusted_path`]. A refusal has the kind `PermissionDenied` and
/// contains a [`DirRefused`].
///
/// Returns the directory to open files in. For root that is the canonical
/// path, which is what was checked: `dir` may lead through a link in a
/// directory that another user controls.
#[must_use = "open files under the returned path, which is the one that was checked"]
pub fn ensure_trusted_dir(dir: &Path) -> io::Result<PathBuf> {
    ensure_dir(dir, required_check(running_as_root()))
}

/// [`ensure_trusted_dir`], but create `dir` and its parents if necessary.
///
/// For root, the part of the path that exists is checked first, so that no
/// directory is created where another user could have redirected it.
#[must_use = "open files under the returned path, which is the one that was checked"]
pub fn create_trusted_dir(dir: &Path) -> io::Result<PathBuf> {
    create_dir(dir, required_check(running_as_root()))
}

fn untrusted(reason: String) -> io::Error {
    let is_symlink = false;
    DirRefused { reason, is_symlink }.into()
}

/// `create_dir_all` with mode 0755, whatever the umask would allow. A
/// directory that others can write to would be refused right afterwards.
fn make_dirs(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o755);
    builder.create(dir)
}

fn ensure_dir(dir: &Path, check: Option<&TrustCheck<'_>>) -> io::Result<PathBuf> {
    if fs::symlink_metadata(dir)?.file_type().is_symlink() {
        let target = fs::read_link(dir)
            .map(|target| format!(" to {}", target.display()))
            .unwrap_or_default();
        return Err(DirRefused {
            reason: format!("directory {} is a symbolic link{target}", dir.display()),
            is_symlink: true,
        }
        .into());
    }
    let Some(check) = check else {
        return Ok(dir.to_path_buf());
    };
    let canonical = dir.canonicalize()?;
    check(&canonical).map_err(untrusted)?;
    Ok(canonical)
}

fn create_dir(dir: &Path, check: Option<&TrustCheck<'_>>) -> io::Result<PathBuf> {
    let Some(check) = check else {
        make_dirs(dir)?;
        return ensure_dir(dir, None);
    };
    let existing = dir
        .ancestors()
        .find(|ancestor| ancestor.symlink_metadata().is_ok())
        .unwrap_or(Path::new(""));
    if existing == dir {
        return ensure_dir(dir, Some(check));
    }
    let base = if existing.as_os_str().is_empty() {
        Path::new(".").canonicalize()?
    } else {
        existing.canonicalize()?
    };
    check(&base).map_err(untrusted)?;
    let target = base.join(dir.strip_prefix(existing).unwrap_or(dir));
    make_dirs(&target)?;
    ensure_dir(&target, Some(check))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn create_new_secure_creates_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.toml");
        let mut f = create_new_secure(&path).expect("create should succeed");
        f.write_all(b"hello\n").unwrap();
        drop(f);
        let mut content = String::new();
        File::open(&path)
            .unwrap()
            .read_to_string(&mut content)
            .unwrap();
        assert_eq!(content, "hello\n");
    }

    #[test]
    fn create_new_secure_refuses_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("already.toml");
        std::fs::write(&path, b"existing").unwrap();
        let result = create_new_secure(&path);
        assert!(
            result.is_err(),
            "create_new_secure must refuse to clobber existing"
        );
    }

    #[cfg(unix)]
    #[test]
    fn create_new_secure_refuses_symlink() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::write(&target, "do-not-clobber").unwrap();
        let link = dir.path().join("link");
        symlink(&target, &link).unwrap();
        let result = create_new_secure(&link);
        assert!(result.is_err(), "must refuse to follow symlink");
        let remaining = std::fs::read_to_string(&target).unwrap();
        assert_eq!(remaining, "do-not-clobber");
    }

    #[cfg(unix)]
    #[test]
    fn create_new_secure_sets_0o600_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mode.toml");
        let _ = create_new_secure(&path).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn write_atomic_secure_replaces_existing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("replace.toml");
        std::fs::write(&path, b"old").unwrap();
        write_atomic_secure(&path, b"new-content").unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content, "new-content");
    }

    #[test]
    fn write_atomic_secure_creates_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new-atomic.toml");
        write_atomic_secure(&path, b"fresh").unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content, "fresh");
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_secure_sets_0o600_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("atomic-mode.toml");
        write_atomic_secure(&path, b"content").unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn ensure_trusted_dir_refuses_a_symlinked_directory() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let link = dir.path().join("link");
        std::fs::create_dir(&target).unwrap();
        symlink(&target, &link).unwrap();

        // The check that root adds comes on top, never instead.
        for check in [None, Some(&(|_: &Path| Ok(())) as &TrustCheck<'_>)] {
            let error = ensure_dir(&link, check).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert!(DirRefused::in_error(&error).unwrap().is_symlink);
            assert!(create_dir(&link, check).is_err());
            assert!(ensure_dir(&target, check).is_ok());
        }
        assert!(ensure_trusted_dir(&link).is_err());
        assert!(create_trusted_dir(&link).is_err());
    }

    #[test]
    fn a_missing_directory_is_reported_or_created() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("a").join("b");
        let error = ensure_dir(&missing, None).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(create_dir(&missing, None).unwrap(), missing);
        assert!(missing.is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn root_gets_the_path_that_was_checked() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        std::fs::create_dir(base.join("real")).unwrap();
        symlink(base.join("real"), base.join("link")).unwrap();
        let seen = std::cell::RefCell::new(Vec::new());
        let check = |path: &Path| {
            seen.borrow_mut().push(path.to_path_buf());
            Ok(())
        };

        let created = create_dir(&base.join("link").join("a").join("b"), Some(&check)).unwrap();

        // Through the link, and the existing part before anything is made.
        let expected = base.join("real").join("a").join("b");
        assert_eq!(created, expected);
        assert_eq!(*seen.borrow(), [base.join("real"), expected]);
    }

    #[test]
    fn root_creates_nothing_below_a_directory_it_does_not_trust() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("a").join("b");
        let error = create_dir(&missing, Some(&|_| Err("theirs".to_string()))).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(error.to_string(), "theirs");
        assert!(!DirRefused::in_error(&error).unwrap().is_symlink);
        assert!(!dir.path().join("a").exists());
    }

    #[test]
    fn only_root_checks_who_controls_the_directory() {
        assert!(required_check(false).is_none());
        let check = required_check(true).expect("root has a check");
        // Below the world-writable `/tmp`, except on targets without modes.
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        assert_eq!(check(&dir), reject_untrusted_path(&dir));
    }

    #[cfg(unix)]
    #[test]
    fn directories_are_created_without_write_access_for_others() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("a").join("b");
        create_dir(&dir, None).unwrap();
        for path in [&dir, &temp.path().join("a")] {
            let mode = path.metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o022, 0, "{mode:o}");
        }
    }
}
