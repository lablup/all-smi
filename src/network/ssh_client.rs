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

//! russh-backed SSH session manager for `view --ssh` (issue #194).
//!
//! The [`SshSession`] struct wraps a single long-lived SSH connection
//! to one target, owning the russh client [`client::Handle`] and
//! exposing [`SshSession::exec`] for one-shot command execution on a
//! new channel per call. Connections opened through [`SshSession::connect`]
//! keep a TCP keep-alive interval so idle sessions are pruned by the
//! remote sshd and do not stack up silently.
//!
//! Authentication precedence (from issue #194):
//! 1. `--ssh-key <path>` (explicit key)
//! 2. `SSH_AUTH_SOCK` (OpenSSH agent) — via `ssh-agent-client-rs` crate
//!    if present; see note below.
//! 3. `~/.ssh/id_ed25519`
//! 4. `~/.ssh/id_rsa`
//!
//! NOTE: SSH agent forwarding is not attempted in this initial cut;
//! russh supports agent auth through `Handle::authenticate_publickey_with`
//! with an `AgentClient` signer, but it requires a running agent.
//! Detection is deferred until we add agent support in a follow-up. Password auth is intentionally unsupported.
//!
//! Host-key policy: the supplied [`HostKeyVerifier`] receives the
//! server's public key on every connect and returns `Ok(true)` /
//! `Ok(false)`. Three built-in verifiers are shipped, one per policy
//! (see [`StrictHostKey`](crate::network::ssh_transport::StrictHostKey)).

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use russh::client::{self, AuthResult, Handle};
use russh::keys::{PrivateKeyWithHashAlg, PublicKeyOrCertificate, load_secret_key, ssh_key};
use russh::{Channel, ChannelMsg};

use crate::network::ssh_target::SshTarget;

/// Hard ceiling on the size of a single command's stdout we are
/// willing to buffer. Prevents a misbehaving remote from forcing the
/// view process into OOM. The nvidia-smi CSV path returns hundreds
/// of bytes per GPU; 16 MiB is a generous ceiling.
pub const MAX_COMMAND_STDOUT_BYTES: usize = 16 * 1024 * 1024;

/// Hard ceiling on command stderr (same rationale).
pub const MAX_COMMAND_STDERR_BYTES: usize = 1024 * 1024;

/// Per-call command execution timeout. Individual commands MUST honour
/// this or risk holding the connection open forever on a hung remote.
pub const DEFAULT_EXEC_TIMEOUT: Duration = Duration::from_secs(15);

/// russh's inactivity timeout — the client session drops if no data is
/// exchanged for this long. Set conservatively so keep-alive pings keep
/// long-idle view tabs alive while a real dead connection is still
/// detected in reasonable time.
pub const DEFAULT_INACTIVITY: Duration = Duration::from_secs(60);

/// How long to wait for room to queue the close of an abandoned channel.
const CHANNEL_CLOSE_TIMEOUT: Duration = Duration::from_millis(200);

/// Errors emitted by [`SshSession::connect`] / [`SshSession::exec`].
#[derive(Debug, thiserror::Error)]
pub enum SshClientError {
    #[error("SSH I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("SSH protocol error: {0}")]
    Protocol(String),
    #[error("SSH authentication failed for {user}@{host}:{port}")]
    AuthFailed {
        user: String,
        host: String,
        port: u16,
    },
    #[error("SSH host-key rejected for {host}:{port}: {reason}")]
    HostKeyRejected {
        host: String,
        port: u16,
        reason: String,
    },
    #[error("SSH connect timeout after {0:?}")]
    ConnectTimeout(Duration),
    #[error("SSH exec timeout after {0:?}")]
    ExecTimeout(Duration),
    #[error("no usable SSH private key found (tried: {0})")]
    NoUsableKey(String),
    #[error("SSH command output exceeded {limit} bytes")]
    OutputTooLarge { limit: usize },
}

impl SshClientError {
    /// Short human label used by the TUI "connection state" chip.
    pub fn ui_label(&self) -> &'static str {
        match self {
            Self::AuthFailed { .. } => "auth-failed",
            Self::HostKeyRejected { .. } => "host-key-rejected",
            Self::ConnectTimeout(_) => "timeout",
            Self::ExecTimeout(_) => "timeout",
            Self::NoUsableKey(_) => "no-key",
            Self::OutputTooLarge { .. } => "disconnected",
            Self::Io(_) | Self::Protocol(_) => "disconnected",
        }
    }
}

/// Why a host key was rejected. [`Self::as_str`] is the short tag for logs,
/// `Display` the text shown to the operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum HostKeyRejection {
    /// The key is on an applicable `@revoked` line.
    Revoked,
    /// The host is known under another key.
    Changed,
    /// The file has entries that might cover the host but cannot be read.
    UnevaluatedEntries,
    /// The file does not mention the host.
    Unknown,
    /// The `known_hosts` file could not be read.
    Unreadable,
    /// The verifier gave no reason.
    Unspecified,
}

impl HostKeyRejection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Revoked => "revoked",
            Self::Changed => "changed",
            Self::UnevaluatedEntries => "unevaluated-entries",
            Self::Unknown => "unknown",
            Self::Unreadable => "unreadable",
            Self::Unspecified => "unspecified",
        }
    }
}

impl std::fmt::Display for HostKeyRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Revoked => "key is revoked",
            Self::Changed => "key has changed",
            Self::UnevaluatedEntries => "known_hosts entry cannot be read",
            Self::Unknown => "host is not in known_hosts",
            Self::Unreadable => "known_hosts could not be read",
            Self::Unspecified => "refused by the host-key policy",
        })
    }
}

/// Trait implemented by the three host-key verification policies.
#[async_trait]
pub trait HostKeyVerifier: Send + Sync + 'static {
    /// Called once with the server's public key at handshake time.
    ///
    /// Returns `Ok(true)` to accept, `Ok(false)` to reject. The `host`
    /// / `port` arguments identify the target so the `accept-new`
    /// implementation can key its known_hosts entry correctly.
    async fn verify(
        &self,
        host: &str,
        port: u16,
        key: &ssh_key::PublicKey,
    ) -> Result<bool, SshClientError>;

    /// Like [`Self::verify`], but names the reason for a rejection:
    /// `Ok(None)` accepts the key. [`SshSession::connect`] calls this one.
    async fn rejection(
        &self,
        host: &str,
        port: u16,
        key: &ssh_key::PublicKey,
    ) -> Result<Option<HostKeyRejection>, SshClientError> {
        let accepted = self.verify(host, port, key).await?;
        Ok((!accepted).then_some(HostKeyRejection::Unspecified))
    }
}

/// Convenience holder passed to [`SshSession::connect`].
///
/// Host-key policy is not part of the params: the verification decision is
/// made inside the pre-constructed [`HostKeyVerifier`].
pub struct ConnectParams {
    pub target: SshTarget,
    pub explicit_key: Option<PathBuf>,
    /// Limit for TCP connect, key exchange, and authentication together.
    pub connect_timeout: Duration,
    pub inactivity: Duration,
}

impl Default for ConnectParams {
    fn default() -> Self {
        Self {
            target: SshTarget {
                user: String::new(),
                host: String::new(),
                port: 22,
            },
            explicit_key: None,
            connect_timeout: Duration::from_secs(10),
            inactivity: DEFAULT_INACTIVITY,
        }
    }
}

/// A long-lived SSH session against one remote. Cheap to clone because
/// the underlying russh [`Handle`] is internally `Arc`-shared and
/// thread-safe — no external lock is required. Multiple concurrent
/// [`SshSession::exec`] calls on the same session multiplex onto
/// independent SSH channels via russh's built-in channel machinery.
#[derive(Clone)]
pub struct SshSession {
    inner: Arc<Handle<RusshClient>>,
    target: SshTarget,
}

/// russh client handler. Every incoming message is dispatched through
/// this struct; we only care about host-key verification.
struct RusshClient {
    verifier: Arc<dyn HostKeyVerifier>,
    host: String,
    port: u16,
    /// Filled when the key is rejected. russh only reports `UnknownKey`, so
    /// [`SshSession::connect`] reads the cause here.
    rejection: Arc<OnceLock<HostKeyRejection>>,
}

impl client::Handler for RusshClient {
    type Error = russh::Error;

    // Runs for the initial key exchange only. For a rekey we keep russh's
    // default `check_server_key_rekey`, which closes the connection unless
    // the server presents the key accepted here.
    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        // russh passes either a plain host key or an OpenSSH host
        // certificate. Our verifier and known_hosts storage operate on the
        // certified public key in both cases.
        let server_public_key = server_public_key.public_key();
        match self
            .verifier
            .rejection(&self.host, self.port, &server_public_key)
            .await
        {
            Ok(None) => Ok(true),
            Ok(Some(reason)) => {
                let _ = self.rejection.set(reason);
                Ok(false)
            }
            Err(e) => {
                tracing::warn!(
                    host = %self.host,
                    port = self.port,
                    error = %e,
                    "host-key verifier returned an error; rejecting connection"
                );
                Ok(false)
            }
        }
    }
}

impl SshSession {
    /// Open a new SSH session and authenticate.
    ///
    /// `connect_timeout` covers everything that waits for the peer: TCP
    /// connect, key exchange, and authentication.
    pub async fn connect(
        params: ConnectParams,
        verifier: Arc<dyn HostKeyVerifier>,
    ) -> Result<Self, SshClientError> {
        // `client::Config` is non-exhaustive, so it cannot be built with a
        // struct expression.
        let mut config = client::Config::default();
        config.inactivity_timeout = Some(params.inactivity);
        config.keepalive_interval = Some(Duration::from_secs(30));
        config.keepalive_max = 3;
        Self::connect_with_config(params, verifier, config).await
    }

    async fn connect_with_config(
        params: ConnectParams,
        verifier: Arc<dyn HostKeyVerifier>,
        config: client::Config,
    ) -> Result<Self, SshClientError> {
        let target = params.target.clone();
        let host = target.host.clone();
        let port = target.port;

        // Resolve the key to use. We prefer the explicit path; else
        // probe the conventional defaults in ~/.ssh.
        let key_path = resolve_key_path(params.explicit_key.as_deref())
            .ok_or_else(|| SshClientError::NoUsableKey(default_key_probe_paths()))?;

        let key_pair = load_secret_key(&key_path, None).map_err(|e| {
            SshClientError::Protocol(format!(
                "failed to load private key {}: {e}",
                key_path.display()
            ))
        })?;

        let rejection = Arc::new(OnceLock::new());
        let handler = RusshClient {
            verifier,
            host: host.clone(),
            port,
            rejection: Arc::clone(&rejection),
        };

        let handshake = async {
            let mut session = client::connect(Arc::new(config), (host.as_str(), port), handler)
                .await
                .map_err(|e| match (e, rejection.get()) {
                    (russh::Error::UnknownKey, Some(reason)) => SshClientError::HostKeyRejected {
                        host: host.clone(),
                        port,
                        reason: reason.to_string(),
                    },
                    (e, _) => map_russh_error(e, &host, port),
                })?;

            // Attempt publickey auth. russh's `authenticate_publickey` takes
            // the key + the best-supported RSA hash; we simply pass what
            // the session negotiated.
            let best_hash = session
                .best_supported_rsa_hash()
                .await
                .map_err(|e| map_russh_error(e, &host, port))?
                .flatten();
            let auth_res = session
                .authenticate_publickey(
                    target.user.clone(),
                    PrivateKeyWithHashAlg::new(Arc::new(key_pair), best_hash),
                )
                .await
                .map_err(|e| map_russh_error(e, &host, port))?;
            if let AuthResult::Failure {
                remaining_methods, ..
            } = auth_res
            {
                return Err(auth_failure(session, remaining_methods.is_empty(), &target).await);
            }
            Ok(session)
        };

        match tokio::time::timeout(params.connect_timeout, handshake).await {
            Err(_) => Err(SshClientError::ConnectTimeout(params.connect_timeout)),
            Ok(Err(e)) => Err(e),
            Ok(Ok(session)) => Ok(Self {
                inner: Arc::new(session),
                target,
            }),
        }
    }

    /// True when the connection is gone, whether the peer closed it or
    /// russh's keep-alive gave up on it.
    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    /// Execute a command on a fresh channel and collect stdout / exit
    /// status. Bounded by [`DEFAULT_EXEC_TIMEOUT`].
    pub async fn exec(&self, command: &str) -> Result<ExecOutput, SshClientError> {
        self.exec_with_timeout(command, DEFAULT_EXEC_TIMEOUT).await
    }

    pub async fn exec_with_timeout(
        &self,
        command: &str,
        timeout: Duration,
    ) -> Result<ExecOutput, SshClientError> {
        let deadline = tokio::time::Instant::now() + timeout;
        // russh's `client::Handle` is itself internally Arc-shared
        // and Send + Sync; channel_open_session takes `&self` and
        // is safe to call concurrently. No external lock needed.
        let mut channel =
            match tokio::time::timeout_at(deadline, self.inner.channel_open_session()).await {
                Err(_) => return Err(SshClientError::ExecTimeout(timeout)),
                Ok(opened) => opened.map_err(|e| self.map_error(e))?,
            };
        let result = match tokio::time::timeout_at(deadline, self.run(&mut channel, command)).await
        {
            Err(_) => Err(SshClientError::ExecTimeout(timeout)),
            Ok(result) => result,
        };
        if result.is_err() {
            // Dropping a channel does not close it. A probe that times out
            // keeps the session, so an unclosed channel would hold one of
            // the server's session slots for as long as the session lives.
            let _ = tokio::time::timeout(CHANNEL_CLOSE_TIMEOUT, channel.close()).await;
        }
        result
    }

    fn map_error(&self, err: russh::Error) -> SshClientError {
        map_russh_error(err, &self.target.host, self.target.port)
    }

    /// Start `command` on `channel` and collect its output, up to the caps.
    async fn run(
        &self,
        channel: &mut Channel<client::Msg>,
        command: &str,
    ) -> Result<ExecOutput, SshClientError> {
        channel
            .exec(true, command)
            .await
            .map_err(|e| self.map_error(e))?;

        let mut stdout: Vec<u8> = Vec::new();
        let mut stderr: Vec<u8> = Vec::new();
        let mut exit_code: Option<u32> = None;
        // The server ended the channel, with or without an exit status (a
        // command killed by a signal has none).
        let mut ended = false;

        while let Some(msg) = channel.wait().await {
            match msg {
                ChannelMsg::Data { ref data } => {
                    if stdout.len() + data.len() > MAX_COMMAND_STDOUT_BYTES {
                        return Err(SshClientError::OutputTooLarge {
                            limit: MAX_COMMAND_STDOUT_BYTES,
                        });
                    }
                    stdout.extend_from_slice(data);
                }
                ChannelMsg::ExtendedData { ref data, ext: 1 } => {
                    if stderr.len() + data.len() > MAX_COMMAND_STDERR_BYTES {
                        return Err(SshClientError::OutputTooLarge {
                            limit: MAX_COMMAND_STDERR_BYTES,
                        });
                    }
                    stderr.extend_from_slice(data);
                }
                ChannelMsg::ExitStatus { exit_status } => {
                    exit_code = Some(exit_status);
                    ended = true;
                }
                ChannelMsg::Eof | ChannelMsg::Close => {
                    // Keep looping — additional messages may still
                    // arrive (ExitStatus can follow Eof).
                    ended = true;
                }
                _ => {}
            }
        }

        if !ended {
            return Err(SshClientError::Protocol(
                "connection closed while a command was running".to_string(),
            ));
        }
        Ok(ExecOutput {
            stdout: bytes_to_string_zero_copy(stdout),
            stderr: bytes_to_string_zero_copy(stderr),
            exit_status: exit_code,
        })
    }
}

/// Captured output of a single `exec` call.
#[derive(Debug, Clone)]
pub struct ExecOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_status: Option<u32>,
}

impl ExecOutput {
    /// True when `exit_status == Some(0)`.
    pub fn is_success(&self) -> bool {
        self.exit_status == Some(0)
    }
}

/// Convert a byte buffer into a `String` without copying when the bytes
/// are already valid UTF-8 (the common case for SSH stdout from
/// `nvidia-smi` and friends). Only the rare pre-invalid-byte prefix
/// triggers the lossy re-encode, and only for that non-UTF-8 tail.
fn bytes_to_string_zero_copy(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    }
}

/// Classify a failed authentication. russh also reports `Failure`, with no
/// remaining methods, when the connection ends before the server answers.
/// That is not a rejected key and must not be retried as slowly as one, so
/// ask the ended session why it ended.
async fn auth_failure(
    session: Handle<RusshClient>,
    no_methods_left: bool,
    target: &SshTarget,
) -> SshClientError {
    if no_methods_left {
        match session.await {
            // The server did answer, and offers no other method.
            Err(russh::Error::NoAuthMethod) => {}
            Err(e) => return map_russh_error(e, &target.host, target.port),
            Ok(()) => {
                return SshClientError::Protocol(
                    "connection closed during authentication".to_string(),
                );
            }
        }
    }
    SshClientError::AuthFailed {
        user: target.user.clone(),
        host: target.host.clone(),
        port: target.port,
    }
}

/// Map a russh error into our user-facing [`SshClientError`].
fn map_russh_error(err: russh::Error, host: &str, port: u16) -> SshClientError {
    // russh::Error is an enum; convert the classes we explicitly care
    // about (auth, host-key rejection) into typed variants and fall
    // through to Protocol otherwise.
    use russh::Error as E;
    match err {
        E::IO(e) => SshClientError::Io(e),
        E::NotAuthenticated => SshClientError::AuthFailed {
            user: String::new(),
            host: host.to_string(),
            port,
        },
        E::UnknownKey => SshClientError::HostKeyRejected {
            host: host.to_string(),
            port,
            reason: HostKeyRejection::Unspecified.to_string(),
        },
        other => SshClientError::Protocol(format!("{other:?}")),
    }
}

fn resolve_key_path(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        let expanded = crate::common::paths::expand_tilde(p);
        if expanded.exists() {
            return Some(expanded);
        }
        // Explicit paths must exist; returning None here causes
        // [`NoUsableKey`] to surface.
        return None;
    }
    key_probe_paths()
        .into_iter()
        .find(|candidate| candidate.exists())
}

fn key_probe_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(home) = dirs::home_dir() {
        out.push(home.join(".ssh").join("id_ed25519"));
        out.push(home.join(".ssh").join("id_ecdsa"));
        out.push(home.join(".ssh").join("id_rsa"));
    }
    out
}

fn default_key_probe_paths() -> String {
    key_probe_paths()
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
#[path = "ssh_client_tests.rs"]
mod tests;
