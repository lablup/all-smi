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

use super::DeviceResult;
use super::command_executor::{CommandOutput, execute_command_default};
use super::validation::command_problem;

/// How long a failed lookup is remembered. A host can carry a device without
/// its CLI installed, so the search is not repeated on every call, and a CLI
/// installed later is still found after this interval.
const MISS_RETRY_INTERVAL: Duration = Duration::from_secs(60);

/// System directories searched for a tool without a location of its own.
const SYSTEM_DIRS: &[&str] = &["/usr/bin", "/usr/local/bin"];

/// Where older drivers put `nvidia-smi`. Current ones install it into the
/// system directory, which `resolve` searches first.
#[cfg(windows)]
const NVIDIA_SMI_DIRS: &[&str] = &[r"C:\Program Files\NVIDIA Corporation\NVSMI"];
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
    /// Absolute path, kept while it can still be executed.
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

    /// Fixed directories first (on Windows the system directory before them),
    /// then absolute `PATH` entries. A success is cached until the file is
    /// gone, a miss for [`MISS_RETRY_INTERVAL`].
    pub(crate) fn resolve(&self, now: Instant) -> Option<PathBuf> {
        cached_lookup(&self.cache, now, is_executable, || {
            let dirs: Vec<PathBuf> = system_directory()
                .into_iter()
                .chain(self.dirs.iter().map(PathBuf::from))
                .collect();
            locate(self.names, &dirs, std::env::var_os("PATH").as_deref())
        })
    }

    /// [`Self::resolve`] as text, for the `doctor` checks.
    #[cfg(feature = "cli")]
    pub(crate) fn resolve_str(&self) -> Option<String> {
        self.resolve(Instant::now())?.to_str().map(str::to_string)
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

/// The Windows system directory, wherever Windows is installed.
#[cfg(windows)]
fn system_directory() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;

    let mut buffer = [0u16; 260];
    // SAFETY: the call writes at most `buffer.len()` UTF-16 units into it.
    let length = unsafe { GetSystemDirectoryW(Some(&mut buffer)) } as usize;
    // 0 is a failure, and a larger value the size a longer path would need.
    let path = buffer.get(..length).filter(|path| !path.is_empty())?;
    Some(std::ffi::OsString::from_wide(path).into())
}

#[cfg(not(windows))]
fn system_directory() -> Option<PathBuf> {
    None
}

/// Answer from `cache`, calling `locate` only when nothing is cached, the
/// cached path is no longer `usable`, or a `Missing` entry has reached its
/// retry time.
fn cached_lookup(
    cache: &Mutex<Option<Lookup>>,
    now: Instant,
    usable: impl Fn(&Path) -> bool,
    locate: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_ref() {
        Some(Lookup::Found(path)) if usable(path) => return Some(path.clone()),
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
fn locate(names: &[&str], dirs: &[PathBuf], path_var: Option<&OsStr>) -> Option<PathBuf> {
    let on_path: Vec<PathBuf> = path_var
        .map(|value| std::env::split_paths(value).collect())
        .unwrap_or_default();

    [dirs, &on_path].iter().find_map(|group| {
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

/// Whether `execute_command` would run this path. That excludes `..`. Asked
/// again on every retry, so a rejected path is skipped without a message.
fn is_acceptable(path: &Path) -> bool {
    path.to_str()
        .is_some_and(|path| command_problem(path).is_none())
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
        let dirs = [fixed.clone()];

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
        let dirs = [fixed.clone()];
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
        let dirs = [rejected];
        assert_eq!(locate(&["tool"], &dirs, None), None);

        install(&root.path().join("bin"), "tool");
        let traversal = root.path().join("bin").join("..").join("bin");
        let dirs = [traversal];
        assert_eq!(locate(&["tool"], &dirs, None), None);
    }

    #[test]
    fn a_directory_is_not_a_tool() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join(file_name("tool"))).unwrap();
        let dirs = [root.path().to_path_buf()];
        assert_eq!(locate(&["tool"], &dirs, None), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_without_an_execute_bit_is_skipped() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let tool = install(root.path(), "tool");
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o644)).unwrap();
        let dirs = [root.path().to_path_buf()];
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

        assert!(cached_lookup(&cache, t0, |_| true, not_found).is_none());
        assert!(cached_lookup(&cache, t0 + Duration::from_secs(59), |_| true, not_found).is_none());
        assert_eq!(lookups.get(), 1);

        // After the interval a CLI installed in the meantime is found, and
        // from then on the lookup is never repeated.
        let installed = || {
            lookups.set(lookups.get() + 1);
            Some(PathBuf::from("/usr/bin/rbln-stat"))
        };
        let later = t0 + MISS_RETRY_INTERVAL;
        let found = cached_lookup(&cache, later, |_| true, installed);
        assert_eq!(found, Some(PathBuf::from("/usr/bin/rbln-stat")));
        assert!(cached_lookup(&cache, later, |_| true, installed).is_some());
        assert_eq!(lookups.get(), 2);
    }

    #[test]
    fn a_cached_tool_that_is_removed_is_looked_up_again() {
        let root = tempfile::tempdir().unwrap();
        let dirs = [root.path().join("first"), root.path().join("second")];
        let first = install(&dirs[0], "tool");
        let second = install(&dirs[1], "tool");
        let cache = Mutex::new(None);
        let now = Instant::now();
        let find = || {
            cached_lookup(&cache, now, is_executable, || {
                locate(&["tool"], &dirs, None)
            })
        };

        assert_eq!(find(), Some(first.clone()));
        std::fs::remove_file(first).unwrap();
        assert_eq!(find(), Some(second));
    }

    #[cfg(windows)]
    #[test]
    fn the_system_directory_is_found() {
        let dir = system_directory().expect("system directory");
        assert!(dir.is_absolute());
        assert!(dir.join("cmd.exe").is_file());
    }

    #[test]
    fn a_missing_tool_reports_not_found() {
        static ABSENT: ToolPath = ToolPath::new(&["all-smi-no-such-tool"], &[]);
        let error = ABSENT.require().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(ABSENT.execute(&[]).is_err());
    }
}
