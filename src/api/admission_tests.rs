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

//! The token sources and the host comparison (issue #563). How the router
//! answers is covered in `tests/api_admission_test.rs`.

use super::*;

/// The error of a load that has to fail. `Admission` has no `Debug`, which
/// `unwrap_err` would need.
fn load_error(token_file: Option<&str>, token: Option<&str>, hosts: Option<&str>) -> String {
    match Admission::load_from(token_file, token.map(Into::into), hosts.map(Into::into)) {
        Ok(_) => panic!("{token_file:?} {token:?} {hosts:?} was accepted"),
        Err(e) => e,
    }
}

fn load_token(token_file: Option<&str>, token: Option<&str>) -> Option<String> {
    let admission = Admission::load_from(token_file, token.map(Into::into), None)
        .unwrap_or_else(|e| panic!("{e}"));
    admission
        .token
        .map(|token| String::from_utf8(token.to_vec()).unwrap())
}

#[test]
fn no_source_means_no_token() {
    assert_eq!(load_token(None, None), None);
}

#[test]
fn a_token_from_the_environment_is_trimmed() {
    assert_eq!(
        load_token(None, Some(" example-token\n")).as_deref(),
        Some("example-token")
    );
}

/// Every one of these is a configured source, so none may open the server.
/// The message says what is wrong without the token.
#[test]
fn an_unusable_token_in_the_environment_is_an_error() {
    for token in ["", "  \n", "example token", "example\ntoken", "exämple"] {
        let error = load_error(None, Some(token), None);
        assert!(error.contains("ALL_SMI_API_AUTH_TOKEN"), "{error}");
        assert!(token.trim().is_empty() || !error.contains(token), "{error}");
    }
}

#[test]
fn an_unusable_token_file_path_is_an_error_even_next_to_a_good_variable() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing");
    let missing = missing.to_str().unwrap();
    for path in ["", missing, dir.path().to_str().unwrap()] {
        let error = load_error(Some(path), Some("example-token"), None);
        assert!(error.starts_with("auth token file"), "{error}");
    }
    assert!(load_error(Some(missing), None, None).contains(missing));
}

#[cfg(unix)]
mod token_file {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use super::*;

    fn write(dir: &tempfile::TempDir, contents: impl AsRef<[u8]>, mode: u32) -> PathBuf {
        let path = dir.path().join(format!("token-{mode:o}"));
        std::fs::write(&path, contents).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    #[test]
    fn a_private_file_wins_over_the_variable() {
        let dir = tempfile::tempdir().unwrap();
        for mode in [0o600, 0o400] {
            let path = write(&dir, "file-token \n", mode);
            assert_eq!(
                load_token(path.to_str(), Some("other-token")).as_deref(),
                Some("file-token")
            );
        }
    }

    #[test]
    fn a_file_that_others_can_access_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        for mode in [0o644, 0o640, 0o620, 0o604, 0o601] {
            let path = write(&dir, "file-token", mode);
            let error = load_error(path.to_str(), None, None);
            assert!(error.contains(&format!("mode {mode:04o}")), "{error}");
            assert!(!error.contains("file-token"), "{error}");
        }
    }

    #[test]
    fn an_empty_or_oversized_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        for (contents, reason) in [
            (Vec::new(), "empty"),
            (b" \n\n".to_vec(), "empty"),
            (b"one\ntwo\n".to_vec(), "one line"),
            (vec![b'a'; MAX_TOKEN_FILE_BYTES as usize + 1], "larger than"),
        ] {
            let path = write(&dir, contents, 0o600);
            let error = load_error(path.to_str(), None, None);
            assert!(error.contains(reason), "{error}");
        }
        let longest = write(&dir, vec![b'a'; MAX_TOKEN_FILE_BYTES as usize], 0o600);
        assert!(load_token(longest.to_str(), None).is_some());
    }

    #[test]
    fn a_symlink_counts_as_its_target_and_a_special_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let link_to = |name: &str, mode| {
            let link = dir.path().join(name);
            std::os::unix::fs::symlink(write(&dir, "file-token", mode), &link).unwrap();
            link
        };
        assert_eq!(
            load_token(link_to("private", 0o600).to_str(), None).as_deref(),
            Some("file-token")
        );
        let error = load_error(link_to("shared", 0o644).to_str(), None, None);
        assert!(error.contains("mode 0644"), "{error}");

        // Must fail rather than wait for a writer.
        let fifo = dir.path().join("fifo");
        let name = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: `name` is a valid NUL-terminated string for the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let error = load_error(fifo.to_str(), None, None);
        assert!(error.contains("must be a regular file"), "{error}");
    }
}

#[cfg(unix)]
#[test]
fn a_token_file_belongs_to_root_or_to_this_user() {
    assert_eq!(check_owner(1000, 1000), Ok(()));
    assert_eq!(check_owner(0, 1000), Ok(()));
    assert_eq!(check_owner(0, 0), Ok(()));
    for euid in [1000, 0] {
        let error = check_owner(1001, euid).unwrap_err();
        assert!(error.contains("uid 1001"), "{error}");
    }
}

#[test]
fn the_scheme_is_case_insensitive_and_the_token_is_not() {
    let admission = Admission::new(Some("Example-Token"), None).unwrap_or_else(|e| panic!("{e}"));
    let accepts = |values: &[&str]| {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(header::AUTHORIZATION, value.parse().unwrap());
        }
        admission.accepts_credentials(&headers)
    };
    for value in [
        "Bearer Example-Token",
        "bearer Example-Token",
        "BEARER   Example-Token",
    ] {
        assert!(accepts(&[value]), "{value}");
    }
    for value in [
        "",
        "Bearer",
        "Bearer ",
        "BearerExample-Token",
        "Basic Example-Token",
        "Example-Token",
        "Bearer example-token",
        "Bearer Example-Toke",
        "Bearer Example-Token2",
        "Bearer Example-Token Example-Token",
    ] {
        assert!(!accepts(&[value]), "{value}");
    }
    assert!(!accepts(&[]));
    assert!(!accepts(&["Bearer Example-Token", "Bearer other"]));
}

#[test]
fn hosts_are_compared_by_name_and_port() {
    let covers = |entry: &str, requested: &str| {
        let allowed = parse_allowed_hosts(entry).unwrap();
        HostPort::parse(requested).is_some_and(|r| allowed.iter().any(|a| a.covers(&r)))
    };
    for (entry, requested) in [
        ("node-1", "node-1"),
        ("node-1", "NODE-1:9090"),
        ("Node-1.Example:9090", "node-1.example:9090"),
        ("node-1:80", "node-1"),
        ("node-1:80", "node-1:"),
        ("a, node-1 ,,b", "node-1:9090"),
        ("127.0.0.1:9090", "127.0.0.1:9090"),
        ("[::1]:9090", "[::1]:9090"),
        ("[::1]", "[0:0:0:0:0:0:0:1]:9090"),
        ("::1", "[::1]:9090"),
        ("FD00::A", "[fd00::a]"),
    ] {
        assert!(covers(entry, requested), "{entry} / {requested}");
    }
    for (entry, requested) in [
        ("node-1", "node-10"),
        ("node-1", "node-1.example"),
        ("node-1", "x.node-1"),
        ("node-1:9090", "node-1:9091"),
        ("node-1:9090", "node-1"),
        ("[::1]:9090", "[::1]"),
        ("[::1]", "[::2]"),
        // Not a valid `Host`, whatever the list says.
        ("::1", "::1"),
        ("node-1", ""),
        ("node-1", "user@node-1"),
        ("node-1", "node-1:90:90"),
        ("node-1", "node-1:+80"),
        ("node-1", "node-1:99999"),
        ("[::1]", "[::1"),
        ("[::1]", "[::1]x"),
    ] {
        assert!(!covers(entry, requested), "{entry} / {requested}");
    }
}

#[test]
fn an_unusable_allowlist_is_an_error_and_an_empty_one_is_not_set() {
    for hosts in [
        ",",
        "http://node-1",
        "node-1/path",
        "node-1:port",
        "node 1",
        "*",
        "node-1,[::1",
    ] {
        let error = load_error(None, None, Some(hosts));
        assert!(error.contains("ALL_SMI_API_ALLOWED_HOSTS"), "{error}");
    }
    let admission =
        Admission::load_from(None, None, Some("".into())).unwrap_or_else(|e| panic!("{e}"));
    assert!(admission.allowed_hosts.is_none());
}
