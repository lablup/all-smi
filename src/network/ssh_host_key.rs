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

//! Host-key verification policies for `view --ssh` (issue #194).
//!
//! Three verifiers matching the three `--ssh-strict-host-key` CLI
//! modes:
//!
//! * [`PermissiveVerifier`] — `no`, accepts anything (with a prominent
//!   warning log).
//! * [`StrictVerifier`] — `yes`, rejects unless the key is in
//!   `known_hosts`.
//! * [`AcceptNewVerifier`] — `accept-new`, TOFU: accept on first
//!   connect and persist the key, reject if the saved key differs.
//!
//! Reading and writing the file is in `crate::network::known_hosts`,
//! which evaluates hashed entries and `@revoked` lines. Both verifiers
//! that use it apply the same rules, in the order given by `judge`.
//!
//! Kept in its own file so [`crate::network::ssh_client`] stays under
//! the 500-line soft limit.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use russh::keys::ssh_key;

use crate::network::known_hosts::{KnownHostsMatch, known_hosts_append, known_hosts_lookup};
use crate::network::ssh_client::{HostKeyVerifier, SshClientError};
use crate::network::ssh_transport::StrictHostKey;

/// What the `known_hosts` file decides about a presented key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Judgement {
    Trusted,
    /// Rejected under every policy that reads the file, with the reason.
    Rejected(&'static str),
    /// The file says nothing about this host.
    UnknownHost,
}

/// Apply the file's entries to `key`. Revocation comes first, so no other
/// line can restore trust in a revoked key.
fn judge(known: &KnownHostsMatch, key: &ssh_key::PublicKey) -> Judgement {
    // Compare the key data only: `PublicKey` equality includes the
    // comment, which a saved line may have and a presented key never has.
    let contains =
        |keys: &[ssh_key::PublicKey]| keys.iter().any(|k| k.key_data() == key.key_data());
    if contains(&known.revoked) {
        Judgement::Rejected("revoked")
    } else if contains(&known.trusted) {
        Judgement::Trusted
    } else if !known.trusted.is_empty() {
        Judgement::Rejected("changed")
    } else if known.unevaluated > 0 {
        Judgement::Rejected("unevaluated-entries")
    } else {
        Judgement::UnknownHost
    }
}

/// Log a rejection and return the verifier's answer for it.
fn reject(host: &str, port: u16, reason: &'static str) -> Result<bool, SshClientError> {
    tracing::warn!(
        host = host,
        port = port,
        reason = reason,
        "SSH host key rejected"
    );
    Ok(false)
}

/// `--ssh-strict-host-key=no`: accept any key. Logs a warning so the
/// audit trail still shows the decision.
pub struct PermissiveVerifier;

#[async_trait]
impl HostKeyVerifier for PermissiveVerifier {
    async fn verify(
        &self,
        host: &str,
        port: u16,
        _key: &ssh_key::PublicKey,
    ) -> Result<bool, SshClientError> {
        tracing::warn!(
            host = host,
            port = port,
            "ssh-strict-host-key=no: accepting any host key without verification"
        );
        Ok(true)
    }
}

/// `--ssh-strict-host-key=yes`: reject unless the key is already
/// present in the supplied `known_hosts` file. A missing file causes
/// an immediate reject.
pub struct StrictVerifier {
    pub known_hosts_path: PathBuf,
}

#[async_trait]
impl HostKeyVerifier for StrictVerifier {
    async fn verify(
        &self,
        host: &str,
        port: u16,
        key: &ssh_key::PublicKey,
    ) -> Result<bool, SshClientError> {
        let known = match known_hosts_lookup(&self.known_hosts_path, host, port) {
            Ok(k) => k,
            Err(e) => {
                tracing::warn!(
                    host = host,
                    port = port,
                    error = %e,
                    "strict host-key verifier could not read known_hosts"
                );
                return Ok(false);
            }
        };
        match judge(&known, key) {
            Judgement::Trusted => Ok(true),
            Judgement::Rejected(reason) => reject(host, port, reason),
            Judgement::UnknownHost => reject(host, port, "unknown"),
        }
    }
}

/// `--ssh-strict-host-key=accept-new`: accept unknown hosts on first
/// connect, persist the key, but reject subsequent connections whose
/// key differs from what we saved.
///
/// Keeps a per-process in-memory cache of accepted `(host, port,
/// fingerprint)` triples so a persistence failure (read-only fs, full
/// disk, symlink refusal) does not silently downgrade to `accept-any`:
/// a subsequent connection in the same process still detects when the
/// remote's key has changed.
pub struct AcceptNewVerifier {
    pub known_hosts_path: PathBuf,
    memory_cache: Mutex<HashSet<MemoryCacheKey>>,
}

/// `(host, port, openssh-fingerprint)`. Comparing by fingerprint rather
/// than by the full key avoids having to keep `PublicKey` in the set
/// (it is not `Eq + Hash`).
type MemoryCacheKey = (String, u16, String);

impl AcceptNewVerifier {
    pub fn new(known_hosts_path: PathBuf) -> Self {
        Self {
            known_hosts_path,
            memory_cache: Mutex::new(HashSet::new()),
        }
    }

    fn memory_cache_key(host: &str, port: u16, key: &ssh_key::PublicKey) -> MemoryCacheKey {
        (
            host.to_string(),
            port,
            key.fingerprint(ssh_key::HashAlg::Sha256).to_string(),
        )
    }

    fn memory_cache_contains(&self, host: &str, port: u16, key: &ssh_key::PublicKey) -> bool {
        let needle = Self::memory_cache_key(host, port, key);
        match self.memory_cache.lock() {
            Ok(guard) => guard.contains(&needle),
            Err(poisoned) => poisoned.into_inner().contains(&needle),
        }
    }

    fn memory_cache_any_for(&self, host: &str, port: u16) -> bool {
        match self.memory_cache.lock() {
            Ok(guard) => guard.iter().any(|(h, p, _)| h == host && *p == port),
            Err(poisoned) => poisoned
                .into_inner()
                .iter()
                .any(|(h, p, _)| h == host && *p == port),
        }
    }

    fn memory_cache_insert(&self, host: &str, port: u16, key: &ssh_key::PublicKey) {
        let entry = Self::memory_cache_key(host, port, key);
        match self.memory_cache.lock() {
            Ok(mut guard) => {
                guard.insert(entry);
            }
            Err(poisoned) => {
                poisoned.into_inner().insert(entry);
            }
        }
    }
}

#[async_trait]
impl HostKeyVerifier for AcceptNewVerifier {
    async fn verify(
        &self,
        host: &str,
        port: u16,
        key: &ssh_key::PublicKey,
    ) -> Result<bool, SshClientError> {
        let known = match known_hosts_lookup(&self.known_hosts_path, host, port) {
            Ok(k) => k,
            Err(e) => {
                tracing::warn!(
                    host = host,
                    port = port,
                    error = %e,
                    "accept-new: could not read known_hosts, refusing"
                );
                return Ok(false);
            }
        };
        match judge(&known, key) {
            Judgement::Trusted => return Ok(true),
            Judgement::Rejected(reason) => return reject(host, port, reason),
            Judgement::UnknownHost => {}
        }
        // The file does not know the host. A previous connect in this
        // process may have accepted a key it could not persist: only that
        // key is accepted then.
        if self.memory_cache_any_for(host, port) {
            if self.memory_cache_contains(host, port, key) {
                return Ok(true);
            }
            return reject(host, port, "changed");
        }
        // Genuinely first sighting anywhere. Persist; fall back to the
        // in-memory cache if persistence fails so a subsequent connection
        // in the same process can still detect a key change.
        if let Err(e) = known_hosts_append(&self.known_hosts_path, host, port, key) {
            tracing::error!(
                host = host,
                port = port,
                path = %self.known_hosts_path.display(),
                error = %e,
                "accept-new: could not persist host key; caching in memory for this process only"
            );
            self.memory_cache_insert(host, port, key);
        }
        Ok(true)
    }
}

/// Build the right [`HostKeyVerifier`] for a given policy + known-hosts
/// path.
pub fn build_verifier(
    policy: StrictHostKey,
    known_hosts: Option<PathBuf>,
) -> Arc<dyn HostKeyVerifier> {
    let known_hosts_path = known_hosts.unwrap_or_else(default_known_hosts);
    match policy {
        StrictHostKey::No => Arc::new(PermissiveVerifier),
        StrictHostKey::Yes => Arc::new(StrictVerifier { known_hosts_path }),
        StrictHostKey::AcceptNew => Arc::new(AcceptNewVerifier::new(known_hosts_path)),
    }
}

fn default_known_hosts() -> PathBuf {
    if let Some(home) = dirs::home_dir() {
        home.join(".ssh").join("known_hosts")
    } else {
        PathBuf::from("known_hosts")
    }
}

#[cfg(test)]
mod tests {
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
}
