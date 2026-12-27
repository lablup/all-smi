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

//! An in-process SSH server on a loopback port, for the tests of
//! [`crate::network::ssh_client`] and of the `view --ssh` strategy.
//!
//! Keys are derived from fixed seeds at run time and the client key lives
//! in a temporary directory, so no test reads or writes `~/.ssh`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use russh::keys::ssh_key::LineEnding;
use russh::keys::ssh_key::private::{Ed25519Keypair, PrivateKey};
use russh::server::{self, Auth, ChannelOpenHandle, Msg, PublicKeyOffer, Session};
use russh::{Channel, ChannelId};
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};

use crate::network::ssh_target::SshTarget;

/// How the server answers a public key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AuthMode {
    Accept,
    Reject,
    /// Never answer.
    Stall,
    /// Close the connection instead of answering.
    Close,
    /// Answer with `SSH_MSG_DISCONNECT`.
    Disconnect,
}

/// How the server answers one command.
#[derive(Clone, Debug)]
pub(crate) enum ExecReply {
    Exit(u32, String),
    /// Like `Exit`, but not before [`TestSshServer::release`].
    AfterRelease(u32, String),
    /// Accept the command and never answer.
    Hang,
    /// Close the connection.
    Close,
}

type Script = dyn Fn(&str) -> ExecReply + Send + Sync;

struct Shared {
    auth: AuthMode,
    script: Mutex<Arc<Script>>,
    accepted: AtomicUsize,
    auth_attempts: AtomicUsize,
    closed_channels: AtomicUsize,
    /// Every command that was requested.
    commands: Mutex<Vec<String>>,
    /// Do not answer requests to open a channel.
    hold_channels: AtomicBool,
    released: watch::Sender<bool>,
    /// Bumped to close every open connection.
    kill: watch::Sender<u64>,
}

pub(crate) struct TestSshServer {
    addr: SocketAddr,
    shared: Arc<Shared>,
    accept_task: JoinHandle<()>,
}

impl Drop for TestSshServer {
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

/// A throwaway key. It protects nothing: the seed is in this file.
fn test_key(seed: u8) -> PrivateKey {
    PrivateKey::from(Ed25519Keypair::from_seed(&[seed; 32]))
}

/// A client identity file in its own temporary directory.
pub(crate) struct TestIdentity {
    _dir: tempfile::TempDir,
    pub(crate) path: PathBuf,
}

impl TestIdentity {
    pub(crate) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("id_test");
        let pem = test_key(2).to_openssh(LineEnding::LF).unwrap();
        std::fs::write(&path, pem.as_bytes()).unwrap();
        Self { _dir: dir, path }
    }
}

pub(crate) fn test_server_config() -> server::Config {
    let mut config = server::Config::default();
    config.keys = vec![test_key(1)];
    config.auth_rejection_time = Duration::ZERO;
    config
}

impl TestSshServer {
    pub(crate) async fn start(
        auth: AuthMode,
        script: impl Fn(&str) -> ExecReply + Send + Sync + 'static,
    ) -> Self {
        Self::start_with_config(auth, script, test_server_config()).await
    }

    pub(crate) async fn start_with_config(
        auth: AuthMode,
        script: impl Fn(&str) -> ExecReply + Send + Sync + 'static,
        config: server::Config,
    ) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let config = Arc::new(config);
        let shared = Arc::new(Shared {
            auth,
            script: Mutex::new(Arc::new(script)),
            accepted: AtomicUsize::new(0),
            auth_attempts: AtomicUsize::new(0),
            closed_channels: AtomicUsize::new(0),
            commands: Mutex::new(Vec::new()),
            hold_channels: AtomicBool::new(false),
            released: watch::Sender::new(false),
            kill: watch::Sender::new(0),
        });
        let for_task = Arc::clone(&shared);
        let accept_task = tokio::spawn(async move {
            // Dropped with this task, which ends every connection.
            let mut connections = JoinSet::new();
            while let Ok((socket, _)) = listener.accept().await {
                for_task.accepted.fetch_add(1, Ordering::SeqCst);
                let handle = Arc::new(OnceLock::new());
                let handler = Connection(Arc::clone(&for_task), Arc::clone(&handle));
                let config = Arc::clone(&config);
                let mut kill = for_task.kill.subscribe();
                connections.spawn(async move {
                    if let Ok((h, session)) = server::start_stream(config, socket, handler).await {
                        let _ = handle.set(h);
                        tokio::select! {
                            _ = session => {}
                            _ = kill.changed() => {}
                        }
                    }
                });
            }
        });
        Self {
            addr,
            shared,
            accept_task,
        }
    }

    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub(crate) fn target(&self) -> SshTarget {
        loopback_target(self.addr.port())
    }

    /// TCP connections accepted so far.
    pub(crate) fn accepted(&self) -> usize {
        self.shared.accepted.load(Ordering::SeqCst)
    }

    /// Public keys offered so far.
    pub(crate) fn auth_attempts(&self) -> usize {
        self.shared.auth_attempts.load(Ordering::SeqCst)
    }

    /// Channels the client closed so far.
    pub(crate) fn closed_channels(&self) -> usize {
        self.shared.closed_channels.load(Ordering::SeqCst)
    }

    /// How often `command` was requested so far.
    pub(crate) fn requests_of(&self, command: &str) -> usize {
        let commands = self.shared.commands.lock().unwrap();
        commands.iter().filter(|c| c.starts_with(command)).count()
    }

    /// Leave requests to open a channel unanswered from now on.
    pub(crate) fn hold_channels(&self) {
        self.shared.hold_channels.store(true, Ordering::SeqCst);
    }

    /// Replace the command script.
    pub(crate) fn set_script(&self, script: impl Fn(&str) -> ExecReply + Send + Sync + 'static) {
        *self.shared.script.lock().unwrap() = Arc::new(script);
    }

    /// Let every `AfterRelease` reply go out, now and later.
    pub(crate) fn release(&self) {
        self.shared.released.send_replace(true);
    }

    /// Close every open connection.
    pub(crate) fn close_connections(&self) {
        self.shared.kill.send_modify(|n| *n += 1);
    }
}

pub(crate) fn loopback_target(port: u16) -> SshTarget {
    SshTarget {
        user: "tester".to_string(),
        host: "127.0.0.1".to_string(),
        port,
    }
}

/// Poll `condition` until it holds. The limit is far above what any test
/// needs, so that a loaded machine does not fail it.
pub(crate) async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !condition() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting: {what}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

struct Connection(Arc<Shared>, Arc<OnceLock<server::Handle>>);

impl server::Handler for Connection {
    type Error = russh::Error;

    async fn auth_publickey_offered(
        &mut self,
        _user: &str,
        _offer: PublicKeyOffer<'_>,
    ) -> Result<Auth, Self::Error> {
        self.0.auth_attempts.fetch_add(1, Ordering::SeqCst);
        match self.0.auth {
            AuthMode::Accept => Ok(Auth::Accept),
            AuthMode::Reject => Ok(Auth::reject()),
            AuthMode::Stall => std::future::pending().await,
            AuthMode::Close => Err(russh::Error::Disconnect),
            AuthMode::Disconnect => {
                // Queued here, and sent before the next client packet is read.
                let handle = self.1.get().unwrap();
                let reason = russh::Disconnect::NoMoreAuthMethodsAvailable;
                let _ = handle
                    .disconnect(reason, "too many failures".into(), String::new())
                    .await;
                Ok(Auth::Accept)
            }
        }
    }

    async fn auth_publickey(
        &mut self,
        _user: &str,
        _key: server::VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        Ok(Auth::Accept)
    }

    async fn channel_open_session(
        &mut self,
        _channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if self.0.hold_channels.load(Ordering::SeqCst) {
            // Dropping `reply` would reject the channel.
            tokio::spawn(async move {
                let _held = reply;
                std::future::pending::<()>().await;
            });
            return Ok(());
        }
        reply.accept().await;
        Ok(())
    }

    async fn channel_close(
        &mut self,
        _channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.0.closed_channels.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let command = String::from_utf8_lossy(data).into_owned();
        self.0.commands.lock().unwrap().push(command.clone());
        let script = Arc::clone(&self.0.script.lock().unwrap());
        let (status, stdout, wait) = match script(&command) {
            ExecReply::Exit(status, stdout) => (status, stdout, false),
            ExecReply::AfterRelease(status, stdout) => (status, stdout, true),
            ExecReply::Hang => return session.channel_success(channel),
            ExecReply::Close => return Err(russh::Error::Disconnect),
        };
        session.channel_success(channel)?;
        let handle = session.handle();
        let mut released = self.0.released.subscribe();
        // Reply from a task, so that the session keeps serving other channels.
        tokio::spawn(async move {
            if wait && released.wait_for(|r| *r).await.is_err() {
                return;
            }
            let _ = handle.data(channel, stdout.into_bytes()).await;
            let _ = handle.exit_status_request(channel, status).await;
            let _ = handle.eof(channel).await;
            let _ = handle.close(channel).await;
        });
        Ok(())
    }
}
