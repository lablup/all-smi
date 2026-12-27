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

//! Whether only an administrator can replace the executable that
//! `service install` registers (issue #578).
//!
//! A system service runs that file at every start, by default as root or
//! LocalSystem. Whoever can change the file, or put another one in its
//! place through a directory above it, therefore gets those rights.
//!
//! The rule is stricter than [`path_trust`], which decides what the
//! *current* process may load: the user who runs `service install` through
//! `sudo` is not trusted here. Like that module, the Unix half reads owners
//! and mode bits, not ACLs.

use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;

#[cfg(unix)]
use crate::utils::path_trust;

/// Err(reason naming the offending path component) when the executable could
/// be replaced by a principal other than root or an administrator.
///
/// `exe` must be the canonical path that gets registered.
#[cfg(unix)]
pub fn check(exe: &Path) -> Result<(), String> {
    check_below(exe, None)
}

/// The executable and its directory must be out of reach for everybody else.
/// Further up, it is enough that nobody can swap the next directory: by
/// default every user may create directories in `C:\`.
#[cfg(windows)]
pub fn check(exe: &Path) -> Result<(), String> {
    use super::win_acl::{Policy, verify};

    for (depth, component) in exe.ancestors().enumerate() {
        let policy = match depth {
            0 | 1 => Policy::strict(None),
            _ => Policy::ancestor(component),
        };
        verify(component, &policy).map_err(|refusal| refusal.problem)?;
    }
    Ok(())
}

/// No service backend exists for other targets.
#[cfg(not(any(unix, windows)))]
pub fn check(_exe: &Path) -> Result<(), String> {
    Ok(())
}

/// [`check`] up to but not including `stop_at`, which only tests pass: their
/// directories are below `/tmp`, which is refused.
#[cfg(unix)]
fn check_below(exe: &Path, stop_at: Option<&Path>) -> Result<(), String> {
    path_trust::check_each_component(exe, stop_at, |_, uid, gid, mode| {
        unix_component_verdict(uid, gid, mode, cfg!(target_os = "macos")).map_err(str::to_string)
    })
}

/// The Unix rule for one component, on plain numbers. The error completes
/// "`<path>` is".
///
/// On macOS, gid 80 is `admin`, whose members may use `sudo` anyway. It has
/// write access to directories such as `/Applications`.
#[cfg(any(unix, test))]
pub(crate) fn unix_component_verdict(
    uid: u32,
    gid: u32,
    mode: u32,
    macos: bool,
) -> Result<(), &'static str> {
    if uid != 0 {
        return Err("not owned by root");
    }
    if mode & 0o002 != 0 {
        return Err("writable by every user");
    }
    if mode & 0o020 != 0 && gid != 0 && !(macos && gid == 80) {
        return Err("writable by a group other than root's");
    }
    Ok(())
}

/// How to get an executable that [`check`] accepts. A complete sentence.
#[cfg(unix)]
pub fn advice(exe: &Path) -> String {
    advice_with(exe, install_dir(|dir| check(dir).is_ok()))
}

/// See the Unix version.
#[cfg(not(unix))]
pub fn advice(exe: &Path) -> String {
    let program_files =
        std::env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into());
    format!(
        "Copy {} to {} (create that folder from an elevated prompt; copy, do not move, so that \
         the file gets the permissions of the folder) and run `service install` with the copy.",
        exe.display(),
        Path::new(&program_files).join("all-smi").display()
    )
}

/// Places for a copy, in order of preference.
#[cfg(unix)]
const INSTALL_DIRS: [&str; 2] = ["/usr/local/bin", "/opt/all-smi/bin"];

/// The first of [`INSTALL_DIRS`] in which a copy would pass. One that does
/// not exist counts when it can be created in a trusted directory.
#[cfg(unix)]
fn install_dir(is_trusted: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    INSTALL_DIRS.iter().map(Path::new).find_map(|dir| {
        let existing = dir.ancestors().find(|path| path.exists())?;
        let canonical = existing.canonicalize().ok()?;
        let missing = dir.strip_prefix(existing).ok()?;
        is_trusted(&canonical).then(|| {
            // `join("")` would add a trailing slash.
            if missing.as_os_str().is_empty() {
                canonical
            } else {
                canonical.join(missing)
            }
        })
    })
}

#[cfg(unix)]
fn advice_with(exe: &Path, dir: Option<PathBuf>) -> String {
    let (Some(dir), Some(name)) = (dir, exe.file_name()) else {
        return "Copy it to a directory that only root can write to, all the way up to `/`, and \
                run `service install` with the copy."
            .to_string();
    };
    let copy = dir.join(name);
    if copy == exe {
        let exe = quoted(exe);
        return format!(
            "If you trust the file, run `sudo chown 0:0 {exe} && sudo chmod 755 {exe}` and \
             install again."
        );
    }
    // Without its companion, the copy would lose the AMD GPUs.
    #[cfg(target_os = "linux")]
    let companion = Some(exe.with_file_name(crate::device::readers::amd::AMD_PLUGIN_FILENAME))
        .filter(|path| path.exists());
    #[cfg(not(target_os = "linux"))]
    let companion: Option<PathBuf> = None;
    let files = match companion {
        Some(companion) => format!("{} {}", quoted(exe), quoted(&companion)),
        None => quoted(exe),
    };
    let mkdir = if dir.exists() {
        String::new()
    } else {
        format!("sudo mkdir -p {} && ", quoted(&dir))
    };
    format!(
        "If you trust the file, install from a copy that only root can replace: `{mkdir}sudo \
         install -m 0755 {files} {}/ && sudo {} service install`, with the options you need.",
        quoted(&dir),
        quoted(&copy)
    )
}

/// `path` as one word for a POSIX shell.
#[cfg(unix)]
fn quoted(path: &Path) -> String {
    let raw = path.display().to_string();
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+".contains(c);
    if raw.chars().all(plain) {
        raw
    } else {
        format!("'{}'", raw.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
#[path = "exe_trust_tests.rs"]
mod tests;
