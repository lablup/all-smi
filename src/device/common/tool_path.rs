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

//! Locating vendor command-line tools.
//!
//! A tool is resolved to an absolute path once and that path is executed, so
//! the usual install directories take precedence over whatever `PATH` holds.
//! The lookup reads the filesystem directly and spawns no `which`.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::command_executor::{CommandOutput, execute_command_default};
use super::{DeviceResult, validate_command};

/// How long a failed lookup is remembered. A host can carry a device without
/// its CLI installed, so the search is not repeated on every call, and a CLI
/// installed later is still found after this interval.
const MISS_RETRY_INTERVAL: Duration = Duration::from_secs(60);

/// System directories searched for a tool without a location of its own.
const SYSTEM_DIRS: &[&str] = &["/usr/bin", "/usr/local/bin"];

/// The driver installs `nvidia-smi` into System32; older ones used NVSMI.
#[cfg(windows)]
const NVIDIA_SMI_DIRS: &[&str] = &[
    r"C:\Windows\System32",
    r"C:\Program Files\NVIDIA Corporation\NVSMI",
];
#[cfg(not(windows))]
const NVIDIA_SMI_DIRS: &[&str] = SYSTEM_DIRS;

pub(crate) static NVIDIA_SMI: ToolPath = ToolPath::new(&["nvidia-smi"], NVIDIA_SMI_DIRS);
pub(crate) static FURIOSA_SMI: ToolPath = ToolPath::new(&["furiosa-smi"], SYSTEM_DIRS);
pub(crate) static HL_SMI: ToolPath = ToolPath::new(
    &["hl-smi"],
    &["/usr/bin", "/usr/local/bin", "/opt/habanalabs/bin"],
);
/// `rbln-smi` is the older name of `rbln-stat`.
pub(crate) static RBLN_STAT: ToolPath =
    ToolPath::new(&["rbln-stat", "rbln-smi"], &["/usr/local/bin", "/usr/bin"]);
#[cfg(target_os = "linux")]
pub(crate) static TT_SMI: ToolPath = ToolPath::new(&["tt-smi"], SYSTEM_DIRS);
#[cfg(target_os = "linux")]
pub(crate) static TPU_INFO: ToolPath = ToolPath::new(&["tpu-info"], SYSTEM_DIRS);

/// The outcome of looking for a tool.
#[derive(Debug, Clone)]
enum Lookup {
    /// Absolute path. Final for the process lifetime.
    Found(PathBuf),
    /// Not installed when last looked for; look again at `retry_at`.
    Missing { retry_at: Instant },
}

/// A vendor tool and where to find it.
pub(crate) struct ToolPath {
    /// Accepted program names, most preferred first.
    names: &'static [&'static str],
    /// Directories searched before `PATH`.
    dirs: &'static [&'static str],
    cache: Mutex<Option<Lookup>>,
}

impl ToolPath {
    pub(crate) const fn new(names: &'static [&'static str], dirs: &'static [&'static str]) -> Self {
        Self {
            names,
            dirs,
            cache: Mutex::new(None),
        }
    }

    /// Fixed directories first, then absolute `PATH` entries. A success is
    /// cached for the process, a miss for [`MISS_RETRY_INTERVAL`].
    pub(crate) fn resolve(&self, now: Instant) -> Option<PathBuf> {
        cached_lookup(&self.cache, now, || {
            locate(self.names, self.dirs, std::env::var_os("PATH").as_deref())
        })
    }

    /// The resolved path, or the `NotFound` error that spawning a missing
    /// program gives.
    pub(crate) fn require(&self) -> io::Result<PathBuf> {
        self.resolve(Instant::now()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("{} not found", self.names.join(" or ")),
            )
        })
    }

    /// [`execute_command_default`] on the resolved path.
    pub(crate) fn execute(&self, args: &[&str]) -> DeviceResult<CommandOutput> {
        execute_command_default(&self.require()?.to_string_lossy(), args)
    }
}

/// Answer from `cache`, calling `locate` only when nothing is cached or a
/// `Missing` entry has reached its retry time.
fn cached_lookup(
    cache: &Mutex<Option<Lookup>>,
    now: Instant,
    locate: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_ref() {
        Some(Lookup::Found(path)) => return Some(path.clone()),
        Some(Lookup::Missing { retry_at }) if now < *retry_at => return None,
        _ => {}
    }
    let located = locate();
    *guard = Some(match &located {
        Some(path) => Lookup::Found(path.clone()),
        None => Lookup::Missing {
            // An unrepresentable deadline degrades to "look again next call".
            retry_at: now.checked_add(MISS_RETRY_INTERVAL).unwrap_or(now),
        },
    });
    located
}

/// Search `dirs`, then the entries of `path_var`, for the first of `names`
/// that can be executed.
///
/// Only absolute directories count. That skips relative and empty `PATH`
/// entries, and on Windows the Unix directories in the tables above, which
/// would otherwise name a folder on the current drive.
fn locate(names: &[&str], dirs: &[&str], path_var: Option<&OsStr>) -> Option<PathBuf> {
    let fixed: Vec<PathBuf> = dirs.iter().map(PathBuf::from).collect();
    let on_path: Vec<PathBuf> = path_var
        .map(|value| std::env::split_paths(value).collect())
        .unwrap_or_default();

    [fixed, on_path].iter().find_map(|group| {
        names.iter().find_map(|name| {
            group
                .iter()
                .filter(|dir| dir.is_absolute())
                .map(|dir| dir.join(file_name(name)))
                .find(|path| is_executable(path) && is_acceptable(path))
        })
    })
}

/// The file a program name stands for. Windows starts only files with an
/// extension, so a script without one must not hide the real tool.
fn file_name(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

/// A regular file (symlinks followed) which, on Unix, has an execute bit.
fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
}

/// Whether `execute_command` would run this path; `validate_command` also
/// rejects `..`.
fn is_acceptable(path: &Path) -> bool {
    path.to_str().is_some_and(validate_command)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn install(dir: &Path, name: &str) -> PathBuf {
        std::fs::create_dir_all(dir).expect("create dir");
        let path = dir.join(file_name(name));
        std::fs::write(&path, "").expect("write tool");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod tool");
        }
        path
    }

    fn path_var(dirs: &[&Path]) -> std::ffi::OsString {
        std::env::join_paths(dirs).expect("join PATH")
    }

    #[test]
    fn a_fixed_directory_wins_over_path() {
        let root = tempfile::tempdir().unwrap();
        let (fixed, on_path) = (root.path().join("fixed"), root.path().join("path"));
        let var = path_var(&[&on_path]);
        let dirs = [fixed.to_str().unwrap()];

        let from_path = install(&on_path, "tool");
        assert_eq!(locate(&["tool"], &dirs, Some(&var)), Some(from_path));

        let from_fixed = install(&fixed, "tool");
        assert_eq!(locate(&["tool"], &dirs, Some(&var)), Some(from_fixed));
    }

    #[test]
    fn a_fixed_directory_wins_even_for_the_less_preferred_name() {
        let root = tempfile::tempdir().unwrap();
        let (fixed, on_path) = (root.path().join("fixed"), root.path().join("path"));
        let var = path_var(&[&on_path]);
        let dirs = [fixed.to_str().unwrap()];
        install(&on_path, "new");
        let old = install(&fixed, "old");
        assert_eq!(locate(&["new", "old"], &dirs, Some(&var)), Some(old));

        let new = install(&fixed, "new");
        assert_eq!(locate(&["new", "old"], &dirs, Some(&var)), Some(new));
    }

    #[test]
    fn relative_and_empty_path_entries_are_ignored() {
        // A directory below the working directory, reachable both ways.
        let cwd = std::env::current_dir().unwrap();
        let root = tempfile::tempdir_in(&cwd).unwrap();
        let tool = install(root.path(), "tool");
        let relative = root.path().strip_prefix(&cwd).unwrap();
        assert!(relative.join(file_name("tool")).exists());

        let var = path_var(&[Path::new(""), relative]);
        assert_eq!(locate(&["tool"], &[], Some(&var)), None);
        let var = path_var(&[Path::new(""), relative, root.path()]);
        assert_eq!(locate(&["tool"], &[], Some(&var)), Some(tool));
        assert_eq!(locate(&["tool"], &[], None), None);
    }

    #[test]
    fn a_path_that_fails_validation_is_a_miss() {
        let root = tempfile::tempdir().unwrap();
        let rejected = root.path().join("Tools (x86)");
        install(&rejected, "tool");
        let dirs = [rejected.to_str().unwrap()];
        assert_eq!(locate(&["tool"], &dirs, None), None);

        install(&root.path().join("bin"), "tool");
        let traversal = root.path().join("bin").join("..").join("bin");
        let dirs = [traversal.to_str().unwrap()];
        assert_eq!(locate(&["tool"], &dirs, None), None);
    }

    #[test]
    fn a_directory_is_not_a_tool() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join(file_name("tool"))).unwrap();
        let dirs = [root.path().to_str().unwrap()];
        assert_eq!(locate(&["tool"], &dirs, None), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_without_an_execute_bit_is_skipped() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let tool = install(root.path(), "tool");
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o644)).unwrap();
        let dirs = [root.path().to_str().unwrap()];
        assert_eq!(locate(&["tool"], &dirs, None), None);
    }

    #[test]
    fn a_missing_cli_is_looked_up_once_per_retry_interval() {
        let cache = Mutex::new(None);
        let lookups = Cell::new(0);
        let not_found = || {
            lookups.set(lookups.get() + 1);
            None
        };
        let t0 = Instant::now();

        assert!(cached_lookup(&cache, t0, not_found).is_none());
        assert!(cached_lookup(&cache, t0 + Duration::from_secs(59), not_found).is_none());
        assert_eq!(lookups.get(), 1);

        // After the interval a CLI installed in the meantime is found, and
        // from then on the lookup is never repeated.
        let installed = || {
            lookups.set(lookups.get() + 1);
            Some(PathBuf::from("/usr/bin/rbln-stat"))
        };
        let later = t0 + MISS_RETRY_INTERVAL;
        let found = cached_lookup(&cache, later, installed);
        assert_eq!(found, Some(PathBuf::from("/usr/bin/rbln-stat")));
        assert!(cached_lookup(&cache, later, installed).is_some());
        assert_eq!(lookups.get(), 2);
    }

    #[test]
    fn a_missing_tool_reports_not_found() {
        static ABSENT: ToolPath = ToolPath::new(&["all-smi-no-such-tool"], &[]);
        let error = ABSENT.require().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(ABSENT.execute(&[]).is_err());
    }
}
