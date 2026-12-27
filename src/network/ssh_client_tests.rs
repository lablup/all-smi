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

//! Tests for [`super`]. The peer is the loopback server in
//! `crate::network::ssh_test_server`.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;
use crate::network::known_hosts::tests::TEST_KEY_A;
use crate::network::ssh_host_key::{PermissiveVerifier, build_verifier};
use crate::network::ssh_test_server::{
    AuthMode, ExecReply, TestIdentity, TestSshServer, loopback_target, test_server_config,
    wait_until,
};
use crate::network::ssh_transport::StrictHostKey;

#[test]
fn error_ui_labels_are_stable() {
    assert_eq!(
        SshClientError::AuthFailed {
            user: "u".to_string(),
            host: "h".to_string(),
            port: 22,
        }
        .ui_label(),
        "auth-failed"
    );
    assert_eq!(
        SshClientError::ConnectTimeout(Duration::from_secs(1)).ui_label(),
        "timeout"
    );
    assert_eq!(
        SshClientError::HostKeyRejected {
            host: "h".to_string(),
            port: 22,
            reason: "x".to_string()
        }
        .ui_label(),
        "host-key-rejected"
    );
}

fn params(target: SshTarget, identity: &TestIdentity, connect_timeout: Duration) -> ConnectParams {
    ConnectParams {
        target,
        explicit_key: Some(identity.path.clone()),
        connect_timeout,
        inactivity: DEFAULT_INACTIVITY,
    }
}

/// Ample time for a connect that is expected to finish.
const GENEROUS: Duration = Duration::from_secs(30);

async fn connect(
    params: ConnectParams,
    verifier: Arc<dyn HostKeyVerifier>,
) -> Result<SshSession, SshClientError> {
    SshSession::connect(params, verifier).await
}

/// The connect error; `SshSession` has no `Debug`.
fn error_of(result: Result<SshSession, SshClientError>) -> SshClientError {
    match result {
        Ok(_) => panic!("the connect must fail"),
        Err(e) => e,
    }
}

#[tokio::test]
async fn connect_times_out_when_auth_stalls() {
    let identity = TestIdentity::new();
    let server = TestSshServer::start(AuthMode::Stall, |_| ExecReply::Hang).await;
    let limit = Duration::from_secs(2);
    // The guard is far below the 60 s after which the inactivity timer would
    // end the attempt.
    let result = tokio::time::timeout(
        Duration::from_secs(20),
        connect(
            params(server.target(), &identity, limit),
            Arc::new(PermissiveVerifier),
        ),
    )
    .await
    .expect("the connect timeout must cover authentication");
    let error = error_of(result);
    assert!(
        matches!(error, SshClientError::ConnectTimeout(d) if d == limit),
        "{error}"
    );
    assert_eq!(server.auth_attempts(), 1, "the stall must be in auth");
}

/// An unencrypted `SSH_MSG_IGNORE`: length 12, 6 bytes of padding, message 2
/// with an empty string.
const IGNORE: [u8; 16] = [0, 0, 0, 12, 6, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

/// What a hostile peer has done and seen.
#[derive(Default)]
struct Peer {
    ignores_sent: AtomicUsize,
    client_closed: AtomicBool,
}

/// Send `first`, then an `SSH_MSG_IGNORE` every 50 ms, until the client
/// closes the connection.
async fn stay_busy(mut client: tokio::net::TcpStream, first: Vec<u8>, peer: Arc<Peer>) {
    let mut buf = vec![0; 16 * 1024];
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    let mut open = client.write_all(&first).await.is_ok();
    while open {
        tokio::select! {
            n = client.read(&mut buf) => open = matches!(n, Ok(n) if n > 0),
            _ = tick.tick() => {
                // A failed write means the same, but the read reports it too.
                if client.write_all(&IGNORE).await.is_ok() {
                    peer.ignores_sent.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
    }
    peer.client_closed.store(true, Ordering::SeqCst);
}

/// Forward one connection to `server` until `take_over` holds, and then
/// [`stay_busy`]. With `rekey`, the peer first starts another key exchange,
/// by sending the server's first `KEXINIT` again.
async fn busy_proxy(
    server: Arc<TestSshServer>,
    take_over: impl Fn(&TestSshServer) -> bool + Send + 'static,
    rekey: bool,
) -> (u16, Arc<Peer>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let peer = Arc::new(Peer::default());
    let for_task = Arc::clone(&peer);
    tokio::spawn(async move {
        let (mut client, _) = listener.accept().await.unwrap();
        let mut upstream = tokio::net::TcpStream::connect(server.addr()).await.unwrap();
        let mut from_server = Vec::new();
        let (mut up, mut down) = (vec![0; 16 * 1024], vec![0; 16 * 1024]);
        let mut tick = tokio::time::interval(Duration::from_millis(10));
        loop {
            tokio::select! {
                biased;
                n = upstream.read(&mut down) => {
                    let n = n.unwrap();
                    from_server.extend_from_slice(&down[..n]);
                    client.write_all(&down[..n]).await.unwrap();
                }
                n = client.read(&mut up) => {
                    let n = n.unwrap();
                    upstream.write_all(&up[..n]).await.unwrap();
                }
                _ = tick.tick() => if take_over(&server) { break },
            }
        }
        let mut first = Vec::new();
        if rekey {
            let banner = from_server.iter().position(|b| *b == b'\n').unwrap() + 1;
            let packet = &from_server[banner..];
            let length = u32::from_be_bytes(packet[..4].try_into().unwrap()) as usize;
            first = packet[..4 + length].to_vec();
            assert_eq!(first[5], 20, "SSH_MSG_KEXINIT");
        }
        stay_busy(client, first, for_task).await;
    });
    (port, peer)
}

/// The proxies insert packets, so these connections use no encryption.
fn plaintext() -> russh::Preferred {
    russh::Preferred {
        cipher: vec![russh::cipher::NONE].into(),
        mac: vec![russh::mac::NONE].into(),
        ..russh::Preferred::default()
    }
}

async fn plaintext_server(auth: AuthMode) -> Arc<TestSshServer> {
    let mut config = test_server_config();
    config.preferred = plaintext();
    let reply = |_: &str| ExecReply::Exit(0, "ok".to_string());
    Arc::new(TestSshServer::start_with_config(auth, reply, config).await)
}

async fn plaintext_connect(
    params: ConnectParams,
    inactivity: Duration,
) -> Result<SshSession, SshClientError> {
    let mut config = client::Config::default();
    config.preferred = plaintext();
    config.inactivity_timeout = Some(inactivity);
    SshSession::connect_with_config(params, Arc::new(PermissiveVerifier), config).await
}

/// Settles the open question of issue #565: russh re-arms its inactivity
/// timer for every packet, so a peer that keeps sending packets without
/// finishing authentication is only stopped by the connect timeout.
#[tokio::test]
async fn connect_times_out_when_the_peer_stays_busy_during_auth() {
    let identity = TestIdentity::new();
    let server = plaintext_server(AuthMode::Stall).await;

    // Silent peer: the inactivity timer ends the attempt. That is not a
    // rejected key.
    let inactivity = Duration::from_millis(1500);
    let silent = params(server.target(), &identity, GENEROUS);
    let error = error_of(plaintext_connect(silent, inactivity).await);
    assert!(matches!(error, SshClientError::Protocol(_)), "{error}");

    // Busy peer: the inactivity timer never fires.
    let in_auth = |server: &TestSshServer| server.auth_attempts() > 1;
    let (port, peer) = busy_proxy(server, in_auth, false).await;
    let limit = inactivity * 3;
    let busy = params(loopback_target(port), &identity, limit);
    let error = error_of(plaintext_connect(busy, inactivity).await);
    assert!(
        matches!(error, SshClientError::ConnectTimeout(d) if d == limit),
        "{error}"
    );
    assert!(peer.ignores_sent.load(Ordering::SeqCst) > 1);
    client_closes(&peer).await;
}

async fn client_closes(peer: &Peer) {
    wait_until("the client closes the socket", || {
        peer.client_closed.load(Ordering::SeqCst)
    })
    .await;
}

/// russh does not notice that its handle is gone while a key exchange is
/// active, and here none ever completes.
#[tokio::test]
async fn timed_out_connect_closes_the_socket_of_a_busy_peer() {
    let identity = TestIdentity::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let peer = Arc::new(Peer::default());
    let for_task = Arc::clone(&peer);
    tokio::spawn(async move {
        let (client, _) = listener.accept().await.unwrap();
        stay_busy(client, b"SSH-2.0-test\r\n".to_vec(), for_task).await;
    });
    let params = params(loopback_target(port), &identity, Duration::from_secs(1));
    let error = error_of(connect(params, Arc::new(PermissiveVerifier)).await);
    assert!(
        matches!(error, SshClientError::ConnectTimeout(_)),
        "{error}"
    );
    client_closes(&peer).await;
}

#[tokio::test]
async fn dropped_session_closes_the_socket_during_a_rekey() {
    let identity = TestIdentity::new();
    let server = plaintext_server(AuthMode::Accept).await;
    let executed = Arc::new(AtomicBool::new(false));
    let take_over = Arc::clone(&executed);
    let take_over = move |_: &TestSshServer| take_over.load(Ordering::SeqCst);
    let (port, peer) = busy_proxy(server, take_over, true).await;
    let params = params(loopback_target(port), &identity, GENEROUS);
    let session = match plaintext_connect(params, DEFAULT_INACTIVITY).await {
        Ok(session) => session,
        Err(e) => panic!("{e}"),
    };
    let clone = session.clone();
    session.exec_with_timeout("x", GENEROUS).await.unwrap();
    executed.store(true, Ordering::SeqCst);
    wait_until("the peer is in the rekey", || {
        peer.ignores_sent.load(Ordering::SeqCst) > 2
    })
    .await;
    drop(session);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!clone.is_closed(), "a clone keeps the connection");
    drop(clone);
    client_closes(&peer).await;
}

/// A channel that opens late could not be closed, so the session is given up.
#[tokio::test]
async fn unanswered_channel_open_is_a_session_failure() {
    let identity = TestIdentity::new();
    let server = TestSshServer::start(AuthMode::Accept, |_| ExecReply::Hang).await;
    server.hold_channels();
    let params = params(server.target(), &identity, GENEROUS);
    let session = match connect(params, Arc::new(PermissiveVerifier)).await {
        Ok(session) => session,
        Err(e) => panic!("{e}"),
    };
    let limit = Duration::from_millis(200);
    let error = session.exec_with_timeout("x", limit).await.unwrap_err();
    assert!(matches!(error, SshClientError::Protocol(_)), "{error}");
}

/// russh reports all of these as an authentication failure. Only an answer
/// may lead to the long retry delay.
#[tokio::test]
async fn closed_connection_during_auth_is_not_a_rejected_key() {
    let identity = TestIdentity::new();
    for (mode, rejected) in [
        (AuthMode::Reject, true),
        (AuthMode::Disconnect, true),
        (AuthMode::Close, false),
    ] {
        let server = TestSshServer::start(mode, |_| ExecReply::Hang).await;
        let params = params(server.target(), &identity, GENEROUS);
        let error = error_of(connect(params, Arc::new(PermissiveVerifier)).await);
        assert_eq!(
            matches!(error, SshClientError::AuthFailed { .. }),
            rejected,
            "{mode:?}: {error}"
        );
    }
}

#[tokio::test]
async fn host_key_rejection_names_the_reason() {
    let identity = TestIdentity::new();
    let server = TestSshServer::start(AuthMode::Accept, |_| ExecReply::Hang).await;
    let port = server.addr().port();
    let host = format!("[127.0.0.1]:{port}");
    let own_key = test_server_config().keys[0]
        .public_key()
        .to_openssh()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("known_hosts");
    for (content, reason) in [
        (String::new(), HostKeyRejection::Unknown),
        (format!("{host} {TEST_KEY_A}\n"), HostKeyRejection::Changed),
        (
            format!("@revoked {host} {own_key}\n"),
            HostKeyRejection::Revoked,
        ),
        (
            format!("|2|unknown|scheme {own_key}\n"),
            HostKeyRejection::UnevaluatedEntries,
        ),
    ] {
        std::fs::write(&path, content).unwrap();
        let verifier = build_verifier(StrictHostKey::Yes, Some(path.clone()));
        let error = error_of(connect(params(server.target(), &identity, GENEROUS), verifier).await);
        match error {
            SshClientError::HostKeyRejected { reason: got, .. } => {
                assert_eq!(got, reason.to_string());
            }
            other => panic!("{reason:?}: {other}"),
        }
    }
    assert_eq!(server.auth_attempts(), 0);
}

#[tokio::test]
async fn timed_out_command_closes_its_channel_and_keeps_the_session() {
    let identity = TestIdentity::new();
    let server = TestSshServer::start(AuthMode::Accept, |cmd| match cmd {
        "hang" => ExecReply::Hang,
        _ => ExecReply::Exit(0, "ok".to_string()),
    })
    .await;
    let params = params(server.target(), &identity, GENEROUS);
    let session = match connect(params, Arc::new(PermissiveVerifier)).await {
        Ok(session) => session,
        Err(e) => panic!("{e}"),
    };
    let error = session
        .exec_with_timeout("hang", Duration::from_millis(300))
        .await
        .unwrap_err();
    assert!(matches!(error, SshClientError::ExecTimeout(_)), "{error}");
    wait_until("the client closes the channel", || {
        server.closed_channels() == 1
    })
    .await;
    let output = session.exec_with_timeout("ok", GENEROUS).await.unwrap();
    assert_eq!(output.stdout, "ok");
    assert!(!session.is_closed());
    server.set_script(|_| ExecReply::Close);
    let error = session.exec_with_timeout("x", GENEROUS).await.unwrap_err();
    assert!(matches!(error, SshClientError::Protocol(_)), "{error}");
    wait_until("the session notices the close", || session.is_closed()).await;
}
