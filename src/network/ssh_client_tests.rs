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

use std::sync::atomic::{AtomicUsize, Ordering};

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

#[test]
fn key_probe_paths_contains_home_ssh_defaults() {
    // Only holds when a home directory is detectable. If the test
    // environment is weird (no HOME) the function returns an empty
    // vector, which is correct behaviour.
    if dirs::home_dir().is_some() {
        let paths = key_probe_paths();
        assert!(
            paths.iter().any(|p| p.ends_with("id_ed25519")),
            "expected id_ed25519 in probe list, got {paths:?}"
        );
        assert!(paths.iter().any(|p| p.ends_with("id_rsa")));
    }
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

/// Forward one connection to `server`. Once the server is stalled in
/// authentication, also send the client an `SSH_MSG_IGNORE` every 50 ms.
async fn busy_proxy(server: Arc<TestSshServer>, ignored: Arc<AtomicUsize>) -> u16 {
    // An unencrypted packet: length 12, 6 bytes of padding, message 2 with
    // an empty string.
    const IGNORE: [u8; 16] = [0, 0, 0, 12, 6, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let earlier_attempts = server.auth_attempts();
    tokio::spawn(async move {
        let (client, _) = listener.accept().await.unwrap();
        let upstream = tokio::net::TcpStream::connect(server.addr()).await.unwrap();
        let (mut client_read, mut client_write) = client.into_split();
        let (mut server_read, mut server_write) = upstream.into_split();
        let to_server = tokio::io::copy(&mut client_read, &mut server_write);
        let to_client = async {
            let mut buf = vec![0; 16 * 1024];
            let mut tick = tokio::time::interval(Duration::from_millis(50));
            loop {
                tokio::select! {
                    biased;
                    n = server_read.read(&mut buf) => match n {
                        Ok(n) if n > 0 => client_write.write_all(&buf[..n]).await?,
                        _ => return std::io::Result::Ok(()),
                    },
                    _ = tick.tick() => if server.auth_attempts() > earlier_attempts {
                        client_write.write_all(&IGNORE).await?;
                        ignored.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
        };
        tokio::select! { _ = to_server => {}, _ = to_client => {} }
    });
    port
}

/// Settles the open question of issue #565: russh re-arms its inactivity
/// timer for every packet, so a peer that keeps sending packets without
/// finishing authentication is only stopped by the connect timeout.
#[tokio::test]
async fn connect_times_out_when_the_peer_stays_busy_during_auth() {
    // The proxy has to insert packets, so this pair uses no encryption.
    fn plaintext() -> russh::Preferred {
        russh::Preferred {
            cipher: vec![russh::cipher::NONE].into(),
            mac: vec![russh::mac::NONE].into(),
            ..russh::Preferred::default()
        }
    }
    async fn attempt(
        identity: &TestIdentity,
        target: SshTarget,
        inactivity: Duration,
        limit: Duration,
    ) -> SshClientError {
        let mut config = client::Config::default();
        config.preferred = plaintext();
        config.inactivity_timeout = Some(inactivity);
        let params = params(target, identity, limit);
        error_of(
            SshSession::connect_with_config(params, Arc::new(PermissiveVerifier), config).await,
        )
    }

    let identity = TestIdentity::new();
    let mut config = test_server_config();
    config.preferred = plaintext();
    let server = TestSshServer::start_with_config(AuthMode::Stall, |_| ExecReply::Hang, config);
    let server = Arc::new(server.await);

    // Silent peer: the inactivity timer ends the attempt. That is not a
    // rejected key.
    let inactivity = Duration::from_millis(1500);
    let error = attempt(&identity, server.target(), inactivity, GENEROUS).await;
    assert!(matches!(error, SshClientError::Protocol(_)), "{error}");

    // Busy peer: the inactivity timer never fires.
    let ignored = Arc::new(AtomicUsize::new(0));
    let port = busy_proxy(Arc::clone(&server), Arc::clone(&ignored)).await;
    let limit = inactivity * 3;
    let error = attempt(&identity, loopback_target(port), inactivity, limit).await;
    assert!(
        matches!(error, SshClientError::ConnectTimeout(d) if d == limit),
        "{error}"
    );
    assert!(ignored.load(Ordering::SeqCst) > 1);
}

/// russh reports both as an authentication failure. Only a rejected key
/// may lead to the long retry delay.
#[tokio::test]
async fn closed_connection_during_auth_is_not_a_rejected_key() {
    let identity = TestIdentity::new();
    for (mode, rejected) in [(AuthMode::Reject, true), (AuthMode::Close, false)] {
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
