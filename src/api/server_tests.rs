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

//! How `run_api_mode` turns its settings into listeners and routers (issue
//! #563).

use std::path::PathBuf;

use clap::Parser;

use super::*;
use crate::cli::{Cli, Commands};

/// What `all-smi api <arguments>` listens on without a config file.
fn endpoints_for(arguments: &[&str]) -> Endpoints {
    let command = ["all-smi", "api"].iter().chain(arguments);
    let Some(Commands::Api(mut args)) = Cli::try_parse_from(command).unwrap().command else {
        panic!("expected the api subcommand");
    };
    args.merge_settings(&Settings::default());
    endpoints(&args)
}

#[test]
fn the_arguments_decide_where_to_listen() {
    for (arguments, expected) in [
        (&[][..], "0.0.0.0:9090"),
        (&["--bind", "127.0.0.1"], "127.0.0.1:9090"),
        (&["--bind", "::1", "--port", "9200"], "[::1]:9200"),
    ] {
        let expected: SocketAddr = expected.parse().unwrap();
        assert_eq!(endpoints_for(arguments).tcp, Some(expected));
    }
    let without_tcp = endpoints_for(&["--port", "0"]);
    #[cfg(unix)]
    {
        assert_eq!(without_tcp.tcp, None);
        assert_eq!(without_tcp.socket, None);
        let socket_only = endpoints_for(&["--port", "0", "--socket"]);
        assert_eq!(socket_only.tcp, None);
        assert_eq!(socket_only.socket.as_deref(), Some(""));
    }
    #[cfg(not(unix))]
    assert_eq!(without_tcp.tcp.unwrap().port(), 0);
}

#[test]
fn an_unread_config_file_stops_only_an_exposed_server() {
    let file = UnreadableFile {
        path: PathBuf::from("config.toml"),
        reason: "permission denied".to_string(),
    };
    let token = Admission::new(Some("example-token"), None).unwrap_or_else(|e| panic!("{e}"));
    let problem = |arguments: &[&str], admission: &Admission| {
        unread_restrictions(Some(&file), &endpoints_for(arguments), admission)
    };
    let open = Admission::open();
    for arguments in [&[][..], &["--bind", "192.0.2.1"], &["--bind", "::"]] {
        let message = problem(arguments, &open).expect("exposed");
        for part in [
            "config.toml",
            "permission denied",
            "--bind",
            "ALL_SMI_API_AUTH_TOKEN",
        ] {
            assert!(message.contains(part), "{message}");
        }
        assert_eq!(problem(arguments, &token), None);
        assert_eq!(
            unread_restrictions(None, &endpoints_for(arguments), &open),
            None
        );
    }
    for address in ["127.0.0.1", "::1"] {
        assert_eq!(problem(&["--bind", address], &open), None);
    }
    #[cfg(unix)]
    assert_eq!(problem(&["--port", "0", "--socket"], &open), None);
}

/// The two listeners must not get each other's router.
#[cfg(unix)]
#[tokio::test]
async fn the_token_is_required_on_tcp_and_not_on_the_unix_socket() {
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream, UnixStream};

    if !crate::common::test_env::in_own_process(
        module_path!(),
        "the_token_is_required_on_tcp_and_not_on_the_unix_socket",
    ) {
        return;
    }
    async fn status(mut stream: impl AsyncRead + AsyncWrite + Unpin) -> String {
        stream
            .write_all(b"GET /metrics HTTP/1.0\r\n\r\n")
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response.lines().next().unwrap().to_string()
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("all-smi.sock");
    // `bind` takes a port that is known in advance, so find a free one.
    let free = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = free.local_addr().unwrap();
    drop(free);
    let bound = listen::bind(Endpoints {
        tcp: Some(address),
        socket: Some(path.to_str().unwrap().to_string()),
    })
    .await
    .unwrap();
    let second = Duration::from_secs(1);
    let state = ApiState::new(
        Arc::new(RwLock::new(AppState::new())),
        FrameBus::new(second, Default::default()),
        Arc::new(CollectionHealth::new(second, second, false)),
    );
    let server = tokio::spawn(async move {
        let admission =
            Admission::new(Some("example-token"), None).unwrap_or_else(|e| panic!("{e}"));
        let limits = ConnLimits::from_env();
        serve(bound, state, &admission, limits, std::future::pending()).await;
    });
    let exchange = async {
        let over_tcp = status(TcpStream::connect(address).await.unwrap()).await;
        assert!(over_tcp.contains(" 401 "), "{over_tcp}");
        let over_unix = status(UnixStream::connect(&path).await.unwrap()).await;
        assert!(over_unix.contains(" 200 "), "{over_unix}");
    };
    tokio::time::timeout(Duration::from_secs(20), exchange)
        .await
        .expect("both listeners answer");
    server.abort();
}
