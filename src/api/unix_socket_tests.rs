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

//! Where the Unix socket goes and what happens to a file that is already
//! there (issue #563).

use std::os::unix::net::UnixListener as StdUnixListener;

use super::*;
use crate::utils::command::new_command;

/// Run the test `name` of this module alone in a process of its own, and
/// return `true` in that process. Binding a socket changes the umask of the
/// process for a moment, and a test that creates a directory at the same time
/// would get one it cannot use.
fn in_own_process(name: &str) -> bool {
    const MARKER: &str = "ALL_SMI_TEST_OWN_PROCESS";
    if std::env::var_os(MARKER).is_some() {
        return true;
    }
    let module = module_path!().split_once("::").unwrap().1;
    let output = new_command(std::env::current_exe().unwrap())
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

fn own_uid() -> u32 {
    Surroundings::of_process().uid
}

/// A user other than root without any of the directories.
fn surroundings(temp_dir: &Path, uid: u32) -> Surroundings {
    Surroundings {
        runtime_directory: None,
        xdg_runtime_dir: None,
        temp_dir: temp_dir.to_path_buf(),
        uid,
    }
}

fn make_dir(parent: &Path, name: &str, mode: u32) -> PathBuf {
    let dir = parent.join(name);
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
    dir
}

#[test]
fn systemd_and_root_directories_come_first() {
    let tmp = tempfile::tempdir().unwrap();
    let runtime = make_dir(tmp.path(), "runtime", 0o755);
    let xdg = make_dir(tmp.path(), "xdg", 0o700);
    for uid in [0, own_uid()] {
        for value in [
            runtime.clone().into_os_string(),
            format!("{}:/run/other", runtime.display()).into(),
        ] {
            let from = Surroundings {
                runtime_directory: Some(value),
                xdg_runtime_dir: Some(xdg.clone().into()),
                ..surroundings(tmp.path(), uid)
            };
            assert_eq!(default_path(&from).unwrap(), runtime.join("all-smi.sock"));
        }
    }
    let root = Surroundings {
        xdg_runtime_dir: Some(xdg.into()),
        ..surroundings(tmp.path(), 0)
    };
    assert_eq!(
        default_path(&root).unwrap(),
        Path::new("/var/run/all-smi.sock")
    );
}

/// The per-user cases need a uid that owns the directories and is not root.
/// Under root, `0` would take the branch before them.
#[test]
fn a_directory_that_others_can_use_is_never_the_default() {
    let uid = own_uid();
    if uid == 0 {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let private = make_dir(tmp.path(), "private", 0o700);
    let shared = make_dir(tmp.path(), "shared", 0o1777);
    let readable = make_dir(tmp.path(), "readable", 0o755);
    let fallback = tmp.path().join(format!("all-smi-{uid}/all-smi.sock"));

    let with_xdg = |dir: &Path| Surroundings {
        xdg_runtime_dir: Some(dir.into()),
        ..surroundings(tmp.path(), uid)
    };
    assert_eq!(
        default_path(&with_xdg(&private)).unwrap(),
        private.join("all-smi.sock")
    );
    let missing = tmp.path().join("missing");
    for dir in [&shared, &readable, &missing, Path::new("relative")] {
        assert_eq!(default_path(&with_xdg(dir)).unwrap(), fallback, "{dir:?}");
    }
    for value in [shared.as_os_str(), "".as_ref(), "relative".as_ref()] {
        let from = Surroundings {
            runtime_directory: Some(value.into()),
            ..surroundings(tmp.path(), uid)
        };
        assert_eq!(default_path(&from).unwrap(), fallback, "{value:?}");
    }
    let mode = std::fs::metadata(fallback.parent().unwrap())
        .unwrap()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
}

#[test]
fn a_fallback_directory_prepared_by_someone_else_is_refused() {
    let uid = own_uid();
    if uid == 0 {
        return;
    }
    let name = format!("all-smi-{uid}");
    let refused = |tmp: &Path, uid: u32| {
        let error = default_path(&surroundings(tmp, uid)).unwrap_err();
        assert!(error.to_string().contains("--socket"), "{error}");
    };

    let tmp = tempfile::tempdir().unwrap();
    make_dir(tmp.path(), &name, 0o755);
    refused(tmp.path(), uid);

    let tmp = tempfile::tempdir().unwrap();
    let elsewhere = make_dir(tmp.path(), "elsewhere", 0o700);
    std::os::unix::fs::symlink(elsewhere, tmp.path().join(&name)).unwrap();
    refused(tmp.path(), uid);

    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join(&name), "").unwrap();
    refused(tmp.path(), uid);

    // Owned by this user, asked for by another one.
    let tmp = tempfile::tempdir().unwrap();
    make_dir(tmp.path(), &format!("all-smi-{}", uid + 1), 0o700);
    refused(tmp.path(), uid + 1);
}

#[tokio::test]
async fn a_file_that_is_not_a_socket_stays_and_fails_the_bind() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("file");
    std::fs::write(&file, "contents").unwrap();
    let link = tmp.path().join("link");
    std::os::unix::fs::symlink(&file, &link).unwrap();
    for path in [&file, &link] {
        let error = bind(path.clone()).await.err().expect("must not bind");
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(path).unwrap(), b"contents");
    }
    assert!(link.is_symlink());
}

#[tokio::test]
async fn a_socket_with_a_live_listener_stays_and_fails_the_bind() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("live.sock");
    let live = StdUnixListener::bind(&path).unwrap();
    let error = bind(path.clone()).await.err().expect("must not bind");
    assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
    live.set_nonblocking(true).unwrap();
    live.accept().expect("the probe reached the live listener");
    std::os::unix::net::UnixStream::connect(&path).expect("the path still leads to it");
}

#[tokio::test]
async fn a_socket_without_a_listener_is_replaced() {
    if !in_own_process("a_socket_without_a_listener_is_replaced") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("stale.sock");
    drop(StdUnixListener::bind(&path).unwrap());
    let (listener, file) = bind(path.clone()).await.unwrap();
    let (client, accepted) =
        tokio::join!(tokio::net::UnixStream::connect(&path), listener.accept());
    client.unwrap();
    accepted.unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    file.remove();
    assert!(!path.exists());

    // A file that took the place of the socket is not ours to remove. The
    // first one is kept, or the new one could get the same inode number.
    let (_listener, file) = bind(path.clone()).await.unwrap();
    std::fs::rename(&path, tmp.path().join("moved")).unwrap();
    std::fs::write(&path, "").unwrap();
    file.remove();
    assert!(path.exists());
}

#[test]
fn the_socket_has_mode_0600_before_any_chmod() {
    if !in_own_process("the_socket_has_mode_0600_before_any_chmod") {
        return;
    }
    // SAFETY: umask(2) cannot fail, and this process runs only this test.
    unsafe { libc::umask(0) };
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("new.sock");
    let _listener = bind_restricted(&path).unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    // SAFETY: as above.
    assert_eq!(unsafe { libc::umask(0) }, 0, "the umask is restored");
}
