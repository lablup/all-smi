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

//! Shared test-only process environment lock.

use std::sync::{Mutex, MutexGuard};

static ENV_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn lock_env() -> MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// A temporary directory in a place that root may keep state files in.
///
/// Root refuses directories below a world-writable one, so the default place,
/// `/tmp`, does not work when the tests run as root, as in a container. For
/// everyone else this is `tempfile::tempdir()`.
#[allow(dead_code, reason = "only some targets and features have such tests")]
pub(crate) fn trusted_tempdir() -> std::io::Result<tempfile::TempDir> {
    use crate::utils::path_trust::{reject_untrusted_path, running_as_root};
    if !running_as_root() {
        return tempfile::tempdir();
    }
    let place = ["/root", "/var/root", "/var/lib", "/"]
        .iter()
        .filter_map(|dir| std::path::Path::new(dir).canonicalize().ok())
        .find(|dir| reject_untrusted_path(dir).is_ok())
        .ok_or_else(|| std::io::Error::other("no directory that only root can write to"))?;
    tempfile::Builder::new().tempdir_in(place)
}

/// Give `dir` mode 0775 and a group that is not gid 0, and return its gid.
#[cfg(unix)]
pub(crate) fn make_group_writable(dir: &std::path::Path) -> u32 {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, chown};
    if std::fs::metadata(dir).unwrap().gid() == 0 {
        // The tests run as root. gid 0 is trusted, so take another one.
        chown(dir, None, Some(1)).unwrap();
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o775)).unwrap();
    std::fs::metadata(dir).unwrap().gid()
}

/// Run the test `name` of `module` alone in a process of its own, and return
/// `true` in that process. For a test that changes the umask, even for a
/// moment: another test that creates a directory at the same time would get
/// one it cannot use.
#[allow(dead_code, reason = "only some targets and features have such tests")]
pub(crate) fn in_own_process(module: &str, name: &str) -> bool {
    const MARKER: &str = "ALL_SMI_TEST_OWN_PROCESS";
    if std::env::var_os(MARKER).is_some() {
        return true;
    }
    let module = module.split_once("::").unwrap().1;
    let output = crate::utils::command::new_command(std::env::current_exe().unwrap())
        .args(["--exact", &format!("{module}::{name}")])
        .env(MARKER, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    false
}
