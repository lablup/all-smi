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

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use russh::keys::ssh_key;

use crate::network::known_hosts::{KnownHostsMatch, known_hosts_append, known_hosts_lookup};
use crate::network::ssh_client::SshClientError;
use crate::network::ssh_transport::StrictHostKey;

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
    /// `Ok(None)` accepts the key. [`SshSession::connect`](crate::network::ssh_client::SshSession::connect) calls this one.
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

/// What the `known_hosts` file decides about a presented key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Judgement {
    Trusted,
    /// Rejected under every policy that reads the file, with the reason.
    Rejected(HostKeyRejection),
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
        Judgement::Rejected(HostKeyRejection::Revoked)
    } else if contains(&known.trusted) {
        Judgement::Trusted
    } else if !known.trusted.is_empty() {
        Judgement::Rejected(HostKeyRejection::Changed)
    } else if known.unevaluated > 0 {
        Judgement::Rejected(HostKeyRejection::UnevaluatedEntries)
    } else {
        Judgement::UnknownHost
    }
}

/// Log a rejection and return the verifier's answer for it.
fn reject(host: &str, port: u16, reason: HostKeyRejection) -> Option<HostKeyRejection> {
    tracing::warn!(
        host = host,
        port = port,
        reason = reason.as_str(),
        "SSH host key rejected"
    );
    Some(reason)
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
        Ok(self.rejection(host, port, key).await?.is_none())
    }

    async fn rejection(
        &self,
        host: &str,
        port: u16,
        key: &ssh_key::PublicKey,
    ) -> Result<Option<HostKeyRejection>, SshClientError> {
        let known = match known_hosts_lookup(&self.known_hosts_path, host, port) {
            Ok(k) => k,
            Err(e) => {
                tracing::warn!(
                    host = host,
                    port = port,
                    error = %e,
                    "strict host-key verifier could not read known_hosts"
                );
                return Ok(Some(HostKeyRejection::Unreadable));
            }
        };
        Ok(match judge(&known, key) {
            Judgement::Trusted => None,
            Judgement::Rejected(reason) => reject(host, port, reason),
            Judgement::UnknownHost => reject(host, port, HostKeyRejection::Unknown),
        })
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
    /// Held while a first sighting is decided and recorded, so that
    /// concurrent connects to one host cannot each accept a different key.
    first_sighting: Mutex<()>,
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
            first_sighting: Mutex::new(()),
        }
    }

    /// What the file decides about `key`. An unreadable file rejects.
    fn judge_from_file(&self, host: &str, port: u16, key: &ssh_key::PublicKey) -> Judgement {
        let known = match known_hosts_lookup(&self.known_hosts_path, host, port) {
            Ok(k) => k,
            Err(e) => {
                tracing::warn!(
                    host = host,
                    port = port,
                    error = %e,
                    "accept-new: could not read known_hosts, refusing"
                );
                return Judgement::Rejected(HostKeyRejection::Unreadable);
            }
        };
        judge(&known, key)
    }

    fn memory_cache_key(host: &str, port: u16, key: &ssh_key::PublicKey) -> MemoryCacheKey {
        (
            host.to_ascii_lowercase(),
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
            Ok(guard) => guard
                .iter()
                .any(|(h, p, _)| h.eq_ignore_ascii_case(host) && *p == port),
            Err(poisoned) => poisoned
                .into_inner()
                .iter()
                .any(|(h, p, _)| h.eq_ignore_ascii_case(host) && *p == port),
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
        Ok(self.rejection(host, port, key).await?.is_none())
    }

    async fn rejection(
        &self,
        host: &str,
        port: u16,
        key: &ssh_key::PublicKey,
    ) -> Result<Option<HostKeyRejection>, SshClientError> {
        match self.judge_from_file(host, port, key) {
            Judgement::Trusted => return Ok(None),
            Judgement::Rejected(reason) => return Ok(reject(host, port, reason)),
            Judgement::UnknownHost => {}
        }
        // The file does not know the host. Another connect to it may be at
        // this point too, so read the file again under the lock.
        let _guard = self
            .first_sighting
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match self.judge_from_file(host, port, key) {
            Judgement::Trusted => return Ok(None),
            Judgement::Rejected(reason) => return Ok(reject(host, port, reason)),
            Judgement::UnknownHost => {}
        }
        // A previous connect in this process may have accepted a key it
        // could not persist: only that key is accepted then.
        if self.memory_cache_any_for(host, port) {
            if self.memory_cache_contains(host, port, key) {
                return Ok(None);
            }
            return Ok(reject(host, port, HostKeyRejection::Changed));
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
        Ok(None)
    }
}

/// Build the right [`HostKeyVerifier`] for a given policy + known-hosts
/// path.
pub fn build_verifier(
    policy: StrictHostKey,
    known_hosts: Option<PathBuf>,
) -> Arc<dyn HostKeyVerifier> {
    let known_hosts_path = resolve_known_hosts(known_hosts);
    match policy {
        StrictHostKey::No => Arc::new(PermissiveVerifier),
        StrictHostKey::Yes => Arc::new(StrictVerifier { known_hosts_path }),
        StrictHostKey::AcceptNew => Arc::new(AcceptNewVerifier::new(known_hosts_path)),
    }
}

/// A `~` from the config file, or from `--ssh-known-hosts=~/...` where the
/// shell leaves it alone, is expanded. Taken literally it would name a file
/// that does not exist, and every host would look unknown.
fn resolve_known_hosts(explicit: Option<PathBuf>) -> PathBuf {
    explicit
        .map(crate::common::paths::expand_tilde)
        .unwrap_or_else(default_known_hosts)
}

fn default_known_hosts() -> PathBuf {
    if let Some(home) = dirs::home_dir() {
        home.join(".ssh").join("known_hosts")
    } else {
        PathBuf::from("known_hosts")
    }
}

#[cfg(test)]
#[path = "ssh_host_key_tests.rs"]
mod tests;
