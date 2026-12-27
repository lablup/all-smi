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

//! Tests for [`super`], and the fixtures its verifier tests share.

use super::*;

/// Two pre-generated ed25519 public keys used by fixtures that
/// need to simulate a "key change" between connections. Generated
/// with `ssh-keygen -t ed25519`; kept as literal strings so tests
/// are hermetic (no RNG, no filesystem) and deterministic across
/// runs. These keys exist only as test fixtures — their private
/// halves are discarded.
pub(crate) const TEST_KEY_A: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILbRhbtx7s0p+e18aTwbGaHN+8UqaBcSRNCE+GU5v6Q7 all-smi-test-a";
pub(crate) const TEST_KEY_B: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIO+UHj3N+jyzN/51w3elCnDai2okb8wc+d4JCKQGd23o all-smi-test-b";

pub(crate) fn test_public_key() -> ssh_key::PublicKey {
    ssh_key::PublicKey::from_openssh(TEST_KEY_A).expect("fixture key A must parse")
}

pub(crate) fn test_public_key_pair() -> (ssh_key::PublicKey, ssh_key::PublicKey) {
    (
        ssh_key::PublicKey::from_openssh(TEST_KEY_A).expect("fixture key A must parse"),
        ssh_key::PublicKey::from_openssh(TEST_KEY_B).expect("fixture key B must parse"),
    )
}

/// `ssh-keygen -H` output for `example.com` and `[example.com]:2222`.
pub(crate) const HASHED_HOST: &str = "|1|2a66/0QpZL03RVrNISwPcSidKjc=|5s/ObH+70ArW2u/d05e938zlaZ0=";
const HASHED_HOST_2222: &str = "|1|Imz4n0McS4WP3t7MjX+eMFJcZz4=|TQmx6oBJ7u4TWel4VrO0U88vKn0=";

/// Host fields that start like a hash but cannot be evaluated.
pub(crate) const UNEVALUABLE_HOSTS: [&str; 5] = [
    "|1|not*base64|5s/ObH+70ArW2u/d05e938zlaZ0=",
    "|1|2a66/0QpZL03RVrNISwPcSidKjc=",
    "|1|2a66/0QpZL03RVrNISwPcSidKjc=|5s/ObH+70ArW2u/d05e938zlaZ0=|AAAA",
    "|1|AAAA|BBBB",
    "|2|2a66/0QpZL03RVrNISwPcSidKjc=|5s/ObH+70ArW2u/d05e938zlaZ0=",
];

fn trusted(path: &Path, host: &str, port: u16) -> Vec<ssh_key::PublicKey> {
    known_hosts_lookup(path, host, port).unwrap().trusted
}

/// `(trusted, revoked, unevaluated)` counts for a file with `content`.
fn counts(content: &str, host: &str, port: u16) -> (usize, usize, usize) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kh");
    std::fs::write(&path, content).unwrap();
    let found = known_hosts_lookup(&path, host, port).unwrap();
    (found.trusted.len(), found.revoked.len(), found.unevaluated)
}

#[test]
fn known_hosts_lookup_matches_hashed_host() {
    let line = format!("{HASHED_HOST} {TEST_KEY_A}\n");
    assert_eq!(counts(&line, "example.com", 22), (1, 0, 0));
    assert_eq!(counts(&line, "EXAMPLE.com", 22), (1, 0, 0));
    assert_eq!(counts(&line, "other.example.com", 22), (0, 0, 0));
    assert_eq!(counts(&line, "example.com", 2222), (0, 0, 0));

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kh");
    std::fs::write(&path, line).unwrap();
    assert_eq!(trusted(&path, "example.com", 22), [test_public_key()]);
}

#[test]
fn known_hosts_lookup_matches_hashed_bracketed_port() {
    let line = format!("{HASHED_HOST_2222} {TEST_KEY_A}\n");
    assert_eq!(counts(&line, "example.com", 2222), (1, 0, 0));
    assert_eq!(counts(&line, "example.com", 22), (0, 0, 0));
}

#[test]
fn known_hosts_lookup_matches_plain_names_and_ports() {
    // The form `ssh` writes: no key comment.
    let key = TEST_KEY_A.rsplit_once(' ').unwrap().0;
    let default_port = format!("Example.com {key}\n");
    assert_eq!(counts(&default_port, "example.com", 22), (1, 0, 0));
    assert_eq!(counts(&default_port, "EXAMPLE.com", 22), (1, 0, 0));
    assert_eq!(counts(&default_port, "example.com", 2222), (0, 0, 0));
    let other_port = format!("[example.com]:2222 {key}\n");
    assert_eq!(counts(&other_port, "Example.com", 2222), (1, 0, 0));
    assert_eq!(counts(&other_port, "example.com", 22), (0, 0, 0));
}

#[test]
fn known_hosts_lookup_reads_past_other_encodings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kh");
    let mut content = b"# caf\xe9\n".to_vec();
    content.extend_from_slice(format!("host {TEST_KEY_A}\n").as_bytes());
    std::fs::write(&path, content).unwrap();
    assert_eq!(trusted(&path, "host", 22), [test_public_key()]);
}

#[test]
fn known_hosts_lookup_counts_unevaluable_hashes() {
    for host in UNEVALUABLE_HOSTS {
        let content = format!("{host} {TEST_KEY_A}\nplain-host {TEST_KEY_B}\n");
        assert_eq!(counts(&content, "plain-host", 22), (1, 0, 1), "{host}");
    }
}

#[test]
fn known_hosts_lookup_counts_matching_line_without_usable_key() {
    for line in ["host ssh-ed25519 AAAAgarbage", "host ssh-ed25519", "host"] {
        assert_eq!(counts(line, "host", 22), (0, 0, 1), "{line}");
        assert_eq!(counts(line, "other", 22), (0, 0, 0), "{line}");
    }
}

#[test]
fn known_hosts_lookup_accepts_any_blanks_between_fields() {
    let fields = TEST_KEY_A.replace(' ', "\t  ");
    assert_eq!(counts(&format!("host\t{fields}"), "host", 22), (1, 0, 0));
    let revoked = format!("@revoked \t*\t{fields}");
    assert_eq!(counts(&revoked, "host", 22), (0, 1, 0));
}

#[test]
fn known_hosts_lookup_applies_revocation_by_host_field() {
    let revoked = |hosts: &str| format!("@revoked {hosts} {TEST_KEY_A}\n");
    for hosts in ["example.com", "EXAMPLE.COM", "a,example.com", HASHED_HOST]
        .into_iter()
        .chain(["*", "*.example.org", "host-?", "!example.com"])
        .chain(UNEVALUABLE_HOSTS)
    {
        let got = counts(&revoked(hosts), "example.com", 22);
        assert_eq!(got, (0, 1, 0), "{hosts}");
    }
    for hosts in ["other", "[example.com]:2222", HASHED_HOST_2222] {
        let got = counts(&revoked(hosts), "example.com", 22);
        assert_eq!(got, (0, 0, 0), "{hosts}");
    }
}

#[test]
fn known_hosts_lookup_counts_revocation_without_usable_key() {
    for line in [
        "@revoked * ssh-ed25519 AAAAgarbage",
        "@revoked *",
        "@revoked",
    ] {
        assert_eq!(counts(line, "host", 22), (0, 0, 1), "{line}");
    }
    let elsewhere = "@revoked other ssh-ed25519 AAAAgarbage";
    assert_eq!(counts(elsewhere, "host", 22), (0, 0, 0));
}

#[test]
fn cert_authority_line_is_not_trusted() {
    for marker in ["@cert-authority", "@unknown"] {
        let line = format!("{marker} host {TEST_KEY_A}\n");
        assert_eq!(counts(&line, "host", 22), (0, 0, 0), "{marker}");
    }
}

#[test]
fn known_hosts_lookup_missing_file_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nonexistent");
    let keys = trusted(&path, "host", 22);
    assert!(keys.is_empty());
}

#[test]
fn known_hosts_lookup_skips_comments() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kh");
    std::fs::write(&path, "# a comment\n\n").unwrap();
    assert!(trusted(&path, "host", 22).is_empty());
}

#[test]
fn known_hosts_lookup_matches_multi_host_line() {
    // OpenSSH-style comma-separated host list: any of the tokens
    // must be accepted as a match for the requested host.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kh");
    let key = test_public_key();
    let key_str = key.to_openssh().unwrap();
    std::fs::write(&path, format!("host-a,host-b,host-c {key_str}\n")).unwrap();

    let keys = trusted(&path, "host-b", 22);
    assert_eq!(keys.len(), 1, "multi-host entry must match middle token");
    assert_eq!(keys[0], key);

    let keys = trusted(&path, "host-c", 22);
    assert_eq!(keys.len(), 1, "multi-host entry must match last token");

    let keys = trusted(&path, "not-in-list", 22);
    assert!(keys.is_empty(), "hostname absent from list must not match");
}

#[cfg(unix)]
#[test]
fn known_hosts_append_refuses_symlink_target() {
    // C1 regression: a pre-planted symlink at the known_hosts path
    // must NOT be dereferenced when we append. The target file
    // must remain untouched.
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let decoy = dir.path().join("decoy.txt");
    std::fs::write(&decoy, b"original-contents\n").unwrap();
    let kh_path = dir.path().join("kh");
    symlink(&decoy, &kh_path).expect("creating symlink");

    let key = test_public_key();
    let err = known_hosts_append(&kh_path, "attacker-host", 22, &key)
        .expect_err("append through symlink must fail");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

    // Decoy file must still contain exactly its original bytes.
    let after = std::fs::read_to_string(&decoy).unwrap();
    assert_eq!(
        after, "original-contents\n",
        "symlink target must not be appended to"
    );
}

#[cfg(unix)]
#[test]
fn known_hosts_append_creates_with_restrictive_mode() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let ssh_dir = dir.path().join("ssh");
    let kh_path = ssh_dir.join("kh");
    let key = test_public_key();
    known_hosts_append(&kh_path, "host", 22, &key).expect("clean append must succeed");

    let dir_mode = std::fs::metadata(&ssh_dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700, "a created parent must be mode 0o700");

    let md = std::fs::metadata(&kh_path).unwrap();
    let mode = md.permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "fresh known_hosts must be mode 0o600");
}

#[cfg(unix)]
#[test]
fn known_hosts_append_refuses_dangling_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("missing");
    let kh_path = dir.path().join("kh");
    std::os::unix::fs::symlink(&target, &kh_path).unwrap();

    let err = known_hosts_append(&kh_path, "host", 22, &test_public_key())
        .expect_err("append through a dangling symlink must fail");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(!target.exists(), "symlink target must not be created");
}

#[test]
fn known_hosts_append_starts_a_new_line() {
    // Without the line break the new entry would become part of the
    // previous line's comment and the host would stay unknown.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kh");
    std::fs::write(&path, format!("first {TEST_KEY_B}")).unwrap();
    let key = test_public_key();
    known_hosts_append(&path, "second", 22, &key).unwrap();
    known_hosts_append(&path, "third", 2222, &key).unwrap();

    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("first {TEST_KEY_B}\nsecond {TEST_KEY_A}\n[third]:2222 {TEST_KEY_A}\n")
    );
}
