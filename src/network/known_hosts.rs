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

//! `known_hosts` parsing and appending for `view --ssh` (issue #561).
//!
//! Evaluated: plain, `[host]:port`, comma-separated, and hashed
//! (`|1|salt|digest`) host fields, and the `@revoked` marker. Not
//! implemented: certificate authority trust (`@cert-authority`) and
//! wildcard or negated host patterns on unmarked lines.
//!
//! [`crate::network::ssh_host_key`] turns the result into a decision.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use data_encoding::BASE64;
use hmac::{Hmac, KeyInit, Mac};
use russh::keys::ssh_key;
use sha1::Sha1;

/// Length of an HMAC-SHA1 digest. OpenSSH uses salts of the same length.
const SHA1_LEN: usize = 20;

/// What a `known_hosts` file says about one `host:port`.
#[derive(Debug, Default)]
pub(crate) struct KnownHostsMatch {
    /// Keys on unmarked lines whose host field matches `host:port`.
    pub trusted: Vec<ssh_key::PublicKey>,
    /// Keys on `@revoked` lines that apply to `host:port`.
    pub revoked: Vec<ssh_key::PublicKey>,
    /// Lines that might cover `host:port` but could not be evaluated.
    pub unevaluated: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HostMatch {
    Yes,
    No,
    Unevaluable,
}

/// The names under which OpenSSH stores a `host:port`.
struct Candidates {
    names: Vec<String>,
    /// OpenSSH lowercases a host name before hashing it.
    hashed_names: Vec<String>,
}

impl Candidates {
    fn new(host: &str, port: u16) -> Self {
        let mut names = vec![format!("[{host}]:{port}")];
        if port == 22 {
            names.push(host.to_string());
        }
        let hashed_names = names.iter().map(|n| n.to_ascii_lowercase()).collect();
        Self {
            names,
            hashed_names,
        }
    }

    /// Evaluate the host field of an unmarked line, which may hold a
    /// comma-separated list. Any one token may match.
    fn matches(&self, host_field: &str) -> HostMatch {
        let mut result = HostMatch::No;
        for token in host_field.split(',') {
            let token_match = if token.starts_with('|') {
                self.matches_hashed(token)
            } else if self.matches_plain(token) {
                HostMatch::Yes
            } else {
                HostMatch::No
            };
            match token_match {
                HostMatch::Yes => return HostMatch::Yes,
                HostMatch::Unevaluable => result = HostMatch::Unevaluable,
                HostMatch::No => {}
            }
        }
        result
    }

    /// Whether a `@revoked` line applies. Anything this parser cannot
    /// evaluate (a pattern, a malformed or unknown hash, a missing host
    /// field) counts as applying: revoking too much is the safe direction,
    /// and the usual revocation line has a wildcard host.
    fn revocation_applies(&self, host_field: &str) -> bool {
        host_field.is_empty()
            || host_field.split(',').any(|token| {
                if token.starts_with('|') {
                    self.matches_hashed(token) != HostMatch::No
                } else {
                    token.starts_with('!')
                        || token.contains(['*', '?'])
                        || self.matches_plain(token)
                }
            })
    }

    /// Host names are case-insensitive, as in OpenSSH. An exact comparison
    /// would make a known host look unknown when the target is typed in
    /// another case.
    fn matches_plain(&self, token: &str) -> bool {
        self.names
            .iter()
            .any(|name| name.eq_ignore_ascii_case(token))
    }

    fn matches_hashed(&self, token: &str) -> HostMatch {
        let Some((salt, digest)) = parse_hashed_token(token) else {
            return HostMatch::Unevaluable;
        };
        let Ok(mac) = Hmac::<Sha1>::new_from_slice(&salt) else {
            return HostMatch::Unevaluable;
        };
        // `verify_slice` compares in constant time.
        let hit = self.hashed_names.iter().any(|name| {
            mac.clone()
                .chain_update(name.as_bytes())
                .verify_slice(&digest)
                .is_ok()
        });
        if hit { HostMatch::Yes } else { HostMatch::No }
    }
}

/// Split `|1|<base64 salt>|<base64 digest>` into salt and digest. `None`
/// for an unknown hash scheme or a token no OpenSSH version writes.
fn parse_hashed_token(token: &str) -> Option<(Vec<u8>, Vec<u8>)> {
    let (salt, digest) = token.strip_prefix("|1|")?.split_once('|')?;
    let salt = BASE64.decode(salt.as_bytes()).ok()?;
    let digest = BASE64.decode(digest.as_bytes()).ok()?;
    (salt.len() == SHA1_LEN && digest.len() == SHA1_LEN).then_some((salt, digest))
}

/// Split off the first whitespace-separated field.
fn split_field(line: &str) -> (&str, &str) {
    match line.split_once(char::is_whitespace) {
        Some((field, rest)) => (field, rest.trim_start()),
        None => (line, ""),
    }
}

/// Parse `<algo> <base64> [comment]`. `from_openssh` accepts only single
/// spaces between the fields, while OpenSSH accepts any run of blanks.
fn parse_key(text: &str) -> Option<ssh_key::PublicKey> {
    let (algorithm, rest) = split_field(text);
    let (data, comment) = split_field(rest);
    ssh_key::PublicKey::from_openssh(&format!("{algorithm} {data} {comment}")).ok()
}

/// Look up everything the `known_hosts`-style file at `path` says about
/// `host:port`. A missing file yields an empty result; any other read
/// error is returned, and callers must reject on it.
///
/// A line that may cover the host but cannot be evaluated is counted in
/// [`KnownHostsMatch::unevaluated`], never dropped, so that a known host
/// cannot pass for an unknown one.
pub(crate) fn known_hosts_lookup(
    path: &Path,
    host: &str,
    port: u16,
) -> Result<KnownHostsMatch, std::io::Error> {
    let mut found = KnownHostsMatch::default();
    // OpenSSH does not require UTF-8, so a comment in another encoding must
    // not make the whole file unreadable. Target hosts are ASCII.
    let content = match std::fs::read(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(found),
        Err(e) => return Err(e),
    };
    let candidates = Candidates::new(host, port);
    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (first, rest) = split_field(line);
        let (keys, key_text) = if first == "@revoked" {
            let (host_field, key_text) = split_field(rest);
            if !candidates.revocation_applies(host_field) {
                continue;
            }
            (&mut found.revoked, key_text)
        } else if first.starts_with('@') {
            // `@cert-authority`: certificate authority trust is not
            // implemented, and the CA key must not pass for a host key.
            // Unknown markers are skipped as well.
            continue;
        } else {
            match candidates.matches(first) {
                HostMatch::Yes => (&mut found.trusted, rest),
                HostMatch::No => continue,
                HostMatch::Unevaluable => {
                    found.unevaluated += 1;
                    continue;
                }
            }
        };
        match parse_key(key_text) {
            Some(key) => keys.push(key),
            None => found.unevaluated += 1,
        }
    }
    Ok(found)
}

/// Append a `host key` entry to `known_hosts` without following
/// symlinks.
///
/// Security: if an attacker controls the directory holding the
/// `known_hosts` file, they could pre-plant a symlink pointing at
/// `~/.bashrc` or another shell rc file. When we then append a new
/// "host key" line, the attacker-chosen bytes (host name + key data)
/// would land in that file. We defend with a double-check:
///
/// 1. `symlink_metadata` — explicit refusal if the target path is a
///    symlink at the time we check.
/// 2. `O_NOFOLLOW` on the `open` syscall (Unix) — the kernel itself
///    refuses to open through a final-component symlink, closing the
///    TOCTOU window between the metadata check and the open.
///
/// The metadata check does not follow the link, so it also refuses a
/// dangling one. Windows has no counterpart to `O_NOFOLLOW` here: a link
/// planted between the check and the open is followed there.
///
/// On create, we set mode `0o600` to match OpenSSH's semantics for new
/// `known_hosts` files.
pub(crate) fn known_hosts_append(
    path: &Path,
    host: &str,
    port: u16,
    key: &ssh_key::PublicKey,
) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            // The mode OpenSSH uses when it creates `~/.ssh`.
            builder.mode(0o700);
        }
        builder.create(parent)?;
    }
    // Reject a pre-existing symlink up-front. This is deliberately
    // checked even on non-Unix platforms so the attack surface is
    // narrowed everywhere.
    match std::fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_symlink() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "refusing to append to symlinked known_hosts at {}",
                    path.display()
                ),
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let host_field = if port == 22 {
        host.to_string()
    } else {
        format!("[{host}]:{port}")
    };
    let key_str = key.to_openssh().map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("could not serialise host key: {e}"),
        )
    })?;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // 0o600 mirrors OpenSSH's default mode for fresh known_hosts
        // files. O_NOFOLLOW closes the TOCTOU window between the
        // symlink_metadata check above and the actual open.
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = opts.open(path)?;
    // Entry form: `host <ssh-ed25519 AAAA… comment>` — the openssh
    // encoding already includes the `<alg> <base64>` prefix, so we
    // just prepend the host field.
    //
    // The file may lack a final line break. One `write_all` keeps the
    // entries of hosts that connect concurrently from interleaving.
    let separator = if ends_mid_line(&mut file)? { "\n" } else { "" };
    file.write_all(format!("{separator}{host_field} {key_str}\n").as_bytes())
}

/// Whether the file's last line has no line break.
fn ends_mid_line(file: &mut std::fs::File) -> Result<bool, std::io::Error> {
    if file.metadata()?.len() == 0 {
        return Ok(false);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0u8];
    file.read_exact(&mut last)?;
    Ok(last != *b"\n")
}

#[cfg(test)]
#[path = "known_hosts_tests.rs"]
pub(crate) mod tests;
