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

//! Tests for [`super`].

use super::*;
use crate::network::known_hosts::tests::{
    HASHED_HOST, TEST_KEY_A, UNEVALUABLE_HOSTS, test_public_key, test_public_key_pair,
};

#[test]
fn build_verifier_picks_correct_type() {
    // We can't easily sniff `Arc<dyn HostKeyVerifier>`'s concrete
    // type, but we can smoke-test the factory on every policy.
    let _ = build_verifier(StrictHostKey::No, None);
    let _ = build_verifier(StrictHostKey::Yes, None);
    let _ = build_verifier(
        StrictHostKey::AcceptNew,
        Some(PathBuf::from("/nonexistent-test-path")),
    );
}

/// Run both verifiers against a file with `content`, assert that
/// neither changes it, and return `(strict, accept_new)`.
async fn verify_both(content: &str, key: &ssh_key::PublicKey) -> (bool, bool) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kh");
    std::fs::write(&path, content).unwrap();
    let strict = build_verifier(StrictHostKey::Yes, Some(path.clone()));
    let strict = strict.verify("example.com", 22, key).await.unwrap();
    let accept_new = build_verifier(StrictHostKey::AcceptNew, Some(path.clone()));
    let accept_new = accept_new.verify("example.com", 22, key).await.unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
    (strict, accept_new)
}

/// Files that trust key A for `example.com` and also revoke it.
fn revoked_fixtures() -> [String; 3] {
    ["example.com", "*", "|2|unknown|scheme"]
        .map(|hosts| format!("example.com {TEST_KEY_A}\n@revoked {hosts} {TEST_KEY_A}\n"))
}

#[tokio::test]
async fn accept_new_rejects_changed_key_for_hashed_host() {
    let (key_a, key_b) = test_public_key_pair();
    let content = format!("{HASHED_HOST} {TEST_KEY_A}\n");
    assert!(!verify_both(&content, &key_b).await.1);
    assert!(verify_both(&content, &key_a).await.1);
}

#[tokio::test]
async fn strict_accepts_key_from_hashed_entry() {
    let (key_a, key_b) = test_public_key_pair();
    let content = format!("{HASHED_HOST} {TEST_KEY_A}\n");
    assert!(verify_both(&content, &key_a).await.0);
    assert!(!verify_both(&content, &key_b).await.0);
}

#[tokio::test]
async fn strict_rejects_revoked_key() {
    for content in revoked_fixtures() {
        let accepted = verify_both(&content, &test_public_key()).await.0;
        assert!(!accepted, "{content}");
    }
}

#[tokio::test]
async fn accept_new_rejects_revoked_key() {
    for content in revoked_fixtures() {
        let accepted = verify_both(&content, &test_public_key()).await.1;
        assert!(!accepted, "{content}");
    }
}

#[tokio::test]
async fn verifiers_ignore_key_comments() {
    // The key a server presents has no comment; a saved line may.
    let mut presented = test_public_key();
    presented.set_comment("");
    let trusted = format!("example.com {TEST_KEY_A}\n");
    assert_eq!(verify_both(&trusted, &presented).await, (true, true));
    let revoked = format!("{trusted}@revoked * {TEST_KEY_A}\n");
    assert_eq!(verify_both(&revoked, &presented).await, (false, false));
}

#[tokio::test]
async fn accept_new_refuses_when_entries_unevaluable() {
    let garbage_key = ["example.com ssh-ed25519 AAAAgarbage\n".to_string()];
    let hosts = UNEVALUABLE_HOSTS.map(|host| format!("{host} {TEST_KEY_A}\n"));
    for content in hosts.into_iter().chain(garbage_key) {
        let accepted = verify_both(&content, &test_public_key()).await;
        assert_eq!(accepted, (false, false), "{content}");
    }
}

#[tokio::test]
async fn accept_new_checks_revocation_before_memory_cache() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kh");
    let key = test_public_key();
    let verifier = AcceptNewVerifier::new(path.clone());
    verifier.memory_cache_insert("example.com", 22, &key);
    assert!(verifier.verify("example.com", 22, &key).await.unwrap());

    std::fs::write(&path, format!("@revoked * {TEST_KEY_A}\n")).unwrap();
    assert!(!verifier.verify("example.com", 22, &key).await.unwrap());
}

#[tokio::test]
async fn accept_new_persists_first_sighting() {
    // Hashed entries of other hosts do not block first use.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kh");
    std::fs::write(&path, format!("{HASHED_HOST} {TEST_KEY_A}\n")).unwrap();
    let (key_a, key_b) = test_public_key_pair();
    let verifier = build_verifier(StrictHostKey::AcceptNew, Some(path));
    assert!(verifier.verify("new-host", 22, &key_a).await.unwrap());
    assert!(verifier.verify("new-host", 22, &key_a).await.unwrap());
    assert!(!verifier.verify("new-host", 22, &key_b).await.unwrap());
}

#[tokio::test]
async fn accept_new_falls_back_to_memory_on_persist_failure() {
    // M4 regression: when the known_hosts path cannot be written
    // (here: points at a non-creatable location), the verifier
    // must still detect a key change on the NEXT connection of
    // the same process by consulting its in-memory cache.
    let dir = tempfile::tempdir().unwrap();
    // Create a read-only directory so append() fails deterministically
    // without relying on OS-level restricted paths.
    let ro_dir = dir.path().join("ro");
    std::fs::create_dir(&ro_dir).unwrap();
    let kh_path = ro_dir.join("known_hosts");
    // Create the file then make it a symlink to itself would be
    // too convoluted; easier: make the parent read-only so
    // create() fails.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perm = std::fs::metadata(&ro_dir).unwrap().permissions();
        perm.set_mode(0o500);
        std::fs::set_permissions(&ro_dir, perm).unwrap();
    }

    let verifier = AcceptNewVerifier::new(kh_path);
    let (key_a, key_b) = test_public_key_pair();

    // First contact: unknown. Persistence fails silently, but the
    // connection is still accepted.
    let first = verifier.verify("host.example", 22, &key_a).await.unwrap();
    assert!(first, "first contact must be accepted (TOFU)");

    // Second contact with same key: must still be accepted via
    // the in-memory cache.
    let second = verifier.verify("host.example", 22, &key_a).await.unwrap();
    assert!(
        second,
        "repeat with same key must be accepted from memory cache"
    );

    // Third contact with a DIFFERENT key: must be rejected. This
    // is the whole point — a persistence failure must not silently
    // degrade to accept-any.
    let rejected = verifier.verify("host.example", 22, &key_b).await.unwrap();
    assert!(
        !rejected,
        "key change after persist-failure must still be rejected"
    );

    // Restore perms so tempdir cleanup can succeed.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perm = std::fs::metadata(&ro_dir).unwrap().permissions();
        perm.set_mode(0o700);
        let _ = std::fs::set_permissions(&ro_dir, perm);
    }
}

#[test]
fn judge_applies_the_rules_in_order() {
    let (a, b) = test_public_key_pair();
    let file = |trusted: &[&ssh_key::PublicKey], revoked: &[&ssh_key::PublicKey], unevaluated| {
        let own = |keys: &[&ssh_key::PublicKey]| keys.iter().map(|k| (*k).clone()).collect();
        KnownHostsMatch {
            trusted: own(trusted),
            revoked: own(revoked),
            unevaluated,
        }
    };
    let rejected = Judgement::Rejected;
    for (known, expected) in [
        (file(&[&a], &[&a], 0), rejected(HostKeyRejection::Revoked)),
        (file(&[], &[&a], 1), rejected(HostKeyRejection::Revoked)),
        // A line that cannot be read does not lock out a known host, and a
        // revocation covers only the key it names.
        (file(&[&a], &[], 1), Judgement::Trusted),
        (file(&[&b, &a], &[&b], 0), Judgement::Trusted),
        (file(&[&b], &[], 1), rejected(HostKeyRejection::Changed)),
        (
            file(&[], &[], 1),
            rejected(HostKeyRejection::UnevaluatedEntries),
        ),
        (file(&[], &[&b], 0), Judgement::UnknownHost),
        (file(&[], &[], 0), Judgement::UnknownHost),
    ] {
        assert_eq!(judge(&known, &a), expected, "{known:?}");
    }
}

#[tokio::test]
async fn accept_new_rejects_changed_key_for_host_in_another_case() {
    let (key_a, key_b) = test_public_key_pair();
    let content = format!("Example.COM {TEST_KEY_A}\n");
    assert_eq!(verify_both(&content, &key_a).await, (true, true));
    assert_eq!(verify_both(&content, &key_b).await, (false, false));
}

#[test]
fn accept_new_accepts_one_key_from_concurrent_first_connects() {
    // Two targets such as `alice@host,bob@host` share one verifier. If
    // they are offered different keys, only one can be a first sighting.
    let (key_a, key_b) = test_public_key_pair();
    for _ in 0..50 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kh");
        let verifier = AcceptNewVerifier::new(path.clone());
        let barrier = std::sync::Barrier::new(2);
        let connect = |key| {
            barrier.wait();
            futures_util::FutureExt::now_or_never(verifier.verify("host", 22, key))
                .expect("verify does not suspend")
                .unwrap()
        };
        let accepted = std::thread::scope(|scope| {
            let first = scope.spawn(|| connect(&key_a));
            let second = scope.spawn(|| connect(&key_b));
            [first.join().unwrap(), second.join().unwrap()]
        });
        assert_eq!(accepted.iter().filter(|ok| **ok).count(), 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 1);
    }
}

#[test]
fn resolve_known_hosts_expands_tilde() {
    if let Some(home) = dirs::home_dir() {
        let resolved = resolve_known_hosts(Some(PathBuf::from("~/custom/known_hosts")));
        assert_eq!(resolved, home.join("custom/known_hosts"));
    }
    let absolute = PathBuf::from("/etc/known_hosts");
    assert_eq!(resolve_known_hosts(Some(absolute.clone())), absolute);
}
