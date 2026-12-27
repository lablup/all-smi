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

//! Finding and loading the private key for `view --ssh`.

use std::path::{Path, PathBuf};

use russh::keys::{PrivateKey, load_secret_key};

use crate::network::ssh_client::SshClientError;

/// Load the explicit key, or else the first of the conventional defaults in
/// `~/.ssh` that exists.
pub(crate) fn load_identity(explicit: Option<&Path>) -> Result<PrivateKey, SshClientError> {
    let candidates = match explicit {
        // An explicit path must exist: there is no fallback to the defaults.
        Some(path) => vec![crate::common::paths::expand_tilde(path)],
        None => key_probe_paths(),
    };
    let Some(path) = candidates.iter().find(|path| path.exists()) else {
        let tried: Vec<String> = candidates.iter().map(|p| p.display().to_string()).collect();
        return Err(SshClientError::NoUsableKey(tried.join(", ")));
    };
    load_secret_key(path, None).map_err(|e| {
        SshClientError::Protocol(format!(
            "failed to load private key {}: {e}",
            path.display()
        ))
    })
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

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn missing_explicit_key_is_named_in_the_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("id_missing");
        let error = load_identity(Some(&path)).unwrap_err().to_string();
        assert!(error.contains(path.to_str().unwrap()), "{error}");
        assert!(!error.contains("id_ed25519"), "{error}");
    }
}
