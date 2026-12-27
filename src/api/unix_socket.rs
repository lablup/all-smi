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

//! The Unix socket of `all-smi api`: where it goes by default, and its life
//! cycle on disk (issue #563).

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use axum::serve::Listener;
use tokio::net::{UnixListener, UnixStream};

use crate::utils::path_trust::effective_uid;

const SOCKET_NAME: &str = "all-smi.sock";

/// How long an existing socket has to accept or refuse a connection. Linux
/// answers at once, with `EAGAIN` when the listen queue of a live server is
/// full. This is for a platform that waits instead.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// The path for the `--socket` value `configured`, where an empty one means
/// the default.
pub(super) fn resolve_path(configured: &str) -> io::Result<PathBuf> {
    if configured.is_empty() {
        default_path(&Surroundings::of_process())
    } else {
        Ok(PathBuf::from(configured))
    }
}

/// What the default path depends on, so that tests can supply it.
struct Surroundings {
    /// `RUNTIME_DIRECTORY`, which systemd sets for `RuntimeDirectory=`.
    runtime_directory: Option<OsString>,
    xdg_runtime_dir: Option<OsString>,
    temp_dir: PathBuf,
    uid: u32,
}

impl Surroundings {
    fn of_process() -> Self {
        Self {
            runtime_directory: std::env::var_os("RUNTIME_DIRECTORY"),
            xdg_runtime_dir: std::env::var_os("XDG_RUNTIME_DIR"),
            temp_dir: std::env::temp_dir(),
            uid: effective_uid(),
        }
    }
}

/// The default socket path. It is never directly in a directory that other
/// users can write to: one of them could take the name first, and either stop
/// this server or answer its clients.
fn default_path(from: &Surroundings) -> io::Result<PathBuf> {
    if let Some(dir) = from.runtime_directory.as_deref().and_then(first_entry)
        && std::fs::metadata(&dir).is_ok_and(|m| m.is_dir() && m.mode() & 0o022 == 0)
    {
        return Ok(dir.join(SOCKET_NAME));
    }
    if from.uid == 0 {
        return Ok(Path::new("/var/run").join(SOCKET_NAME));
    }
    if let Some(dir) = from.xdg_runtime_dir.as_deref().map(Path::new)
        && dir.is_absolute()
        && std::fs::metadata(dir)
            .is_ok_and(|m| m.is_dir() && m.uid() == from.uid && m.mode() & 0o077 == 0)
    {
        return Ok(dir.join(SOCKET_NAME));
    }
    if !from.temp_dir.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the temporary directory (TMPDIR) is not an absolute path",
        ));
    }
    let dir = from.temp_dir.join(format!("all-smi-{}", from.uid));
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => {
            return Err(io::Error::new(
                e.kind(),
                format!("could not create {}: {e}", dir.display()),
            ));
        }
        _ => {}
    }
    // Not `metadata`: a symlink here is someone else's choice of directory.
    let found = std::fs::symlink_metadata(&dir)?;
    if !found.is_dir() || found.uid() != from.uid || found.mode() & 0o777 != 0o700 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} is not a directory of uid {} with mode 0700; pass --socket PATH to use \
                 another place",
                dir.display(),
                from.uid
            ),
        ));
    }
    Ok(dir.join(SOCKET_NAME))
}

/// The first of the colon-separated directories, if it is an absolute path.
fn first_entry(value: &OsStr) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let first = value.as_bytes().split(|b| *b == b':').next()?;
    let path = PathBuf::from(OsStr::from_bytes(first));
    path.is_absolute().then_some(path)
}

/// A listening Unix socket and its file. The file is removed when this is
/// dropped, while the socket still listens: once it is closed, the next server
/// takes over the path, and its file can have the same inode number.
pub(super) struct SocketListener {
    listener: UnixListener,
    file: SocketFile,
}

impl Drop for SocketListener {
    fn drop(&mut self) {
        self.file.remove();
    }
}

impl Listener for SocketListener {
    type Io = UnixStream;
    type Addr = tokio::net::unix::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        // Not the inherent method, which returns errors.
        Listener::accept(&mut self.listener).await
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}

/// The socket file this process created.
struct SocketFile {
    path: PathBuf,
    /// Device and inode, so that [`Self::remove`] can tell it from a file that
    /// has taken its place.
    id: Option<(u64, u64)>,
}

impl SocketFile {
    fn at(path: PathBuf) -> Self {
        let id = file_id(&path);
        Self { path, id }
    }

    /// Remove the file on shutdown, unless it is no longer ours.
    fn remove(&self) {
        if self.id.is_none() || file_id(&self.path) != self.id {
            return;
        }
        match std::fs::remove_file(&self.path) {
            Ok(()) => tracing::info!("Cleaned up socket file: {}", self.path.display()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!("Failed to remove socket file on shutdown: {e}"),
        }
    }
}

fn file_id(path: &Path) -> Option<(u64, u64)> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    Some((metadata.dev(), metadata.ino()))
}

/// Listen on `path` with mode 0600, in place of a socket that a dead server
/// left there. Anything else at the path is an error and stays.
pub(super) async fn bind(path: PathBuf) -> io::Result<SocketListener> {
    if let Some(parent) = path.parent()
        && !parent.exists()
    {
        std::fs::create_dir_all(parent).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("could not create {}: {e}", parent.display()),
            )
        })?;
    }
    remove_stale_socket(&path).await?;
    let listener = bind_restricted(&path)?;
    let file = SocketFile::at(path);
    // The mode is right already. This only makes it independent of how the
    // platform applies the umask to a socket.
    if let Err(e) = std::fs::set_permissions(&file.path, std::fs::Permissions::from_mode(0o600)) {
        tracing::warn!("Failed to set socket permissions: {e}");
    }
    listener.set_nonblocking(true)?;
    Ok(SocketListener {
        listener: UnixListener::from_std(listener)?,
        file,
    })
}

/// Remove the socket at `path` if no server listens on it any more.
///
/// Two servers that start at the same moment can both find the same dead
/// socket. The slower one can then remove the new socket of the other, which
/// keeps running without a reachable socket. This is accepted: it takes two
/// servers on one path, started within the same few microseconds, after a
/// crash. A lock file next to the socket would be the price for closing it.
async fn remove_stale_socket(path: &Path) -> io::Result<()> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if !metadata.file_type().is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "the path exists and is not a socket",
        ));
    }
    let in_use = |reason: String| Err(io::Error::new(io::ErrorKind::AddrInUse, reason));
    let probe = UnixStream::connect(path);
    match tokio::time::timeout(PROBE_TIMEOUT, probe).await {
        Err(_) | Ok(Ok(_)) => in_use("another process is listening on it".to_string()),
        Ok(Err(e)) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(Err(e)) if e.kind() == io::ErrorKind::ConnectionRefused => {
            std::fs::remove_file(path)?;
            tracing::info!("Removed stale socket file: {}", path.display());
            Ok(())
        }
        Ok(Err(e)) => in_use(format!("could not tell whether the socket is in use: {e}")),
    }
}

/// Bind so that the socket has mode 0600 from the moment it exists. Changing
/// the mode afterwards would leave a gap in which others can connect.
fn bind_restricted(path: &Path) -> io::Result<std::os::unix::net::UnixListener> {
    // One change at a time, or a second one would save and later restore the
    // temporary mask.
    static CHANGING_UMASK: Mutex<()> = Mutex::new(());
    let _changing = CHANGING_UMASK.lock().unwrap_or_else(|e| e.into_inner());
    // The umask belongs to the whole process. What another thread creates
    // between these calls is more restricted than intended, never less. The
    // collectors start only after this. The energy WAL task runs already, but
    // does not write until its first interval has passed.
    // SAFETY: umask(2) only swaps a number in the kernel and cannot fail.
    let previous = unsafe { libc::umask(0o177) };
    let listener = std::os::unix::net::UnixListener::bind(path);
    // SAFETY: as above.
    unsafe { libc::umask(previous) };
    listener
}

#[cfg(test)]
#[path = "unix_socket_tests.rs"]
mod tests;
