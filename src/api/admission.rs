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

//! Who may read the TCP endpoints of `all-smi api`: an optional bearer token
//! and an optional `Host` allowlist (issue #563).
//!
//! The Unix socket gets [`Admission::open`]: its 0600 mode is the
//! authentication there. `/-/ready` is exempt from both checks, because it
//! returns only a yes or no and orchestrator probes, which send the address of
//! the pod or host as `Host`, use it.
//!
//! [`Admission`] deliberately has no `Debug`, so that the token cannot end up
//! in a log line.

use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::net::Ipv6Addr;
use std::path::Path;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use subtle::ConstantTimeEq;

use crate::common::config_file::escape_printable;
use crate::common::paths::expand_tilde;
#[cfg(unix)]
use crate::utils::path_trust::effective_uid;

/// The token itself, for when no token file is configured.
const TOKEN_ENV: &str = "ALL_SMI_API_AUTH_TOKEN";

/// Comma-separated `host` or `host:port` values accepted in `Host`.
const ALLOWED_HOSTS_ENV: &str = "ALL_SMI_API_ALLOWED_HOSTS";

/// Far above any real token. A path to something else fails instead of being
/// read into memory.
const MAX_TOKEN_FILE_BYTES: u64 = 4096;

/// The checks a request has to pass.
#[derive(Clone)]
pub struct Admission {
    token: Option<Arc<[u8]>>,
    allowed_hosts: Option<Arc<[HostPort]>>,
}

impl Admission {
    /// Lets every request in.
    pub fn open() -> Self {
        Self {
            token: None,
            allowed_hosts: None,
        }
    }

    /// Require `token`, and a `Host` on the comma-separated `allowed_hosts`,
    /// where given. Fails on a token that no client could send and on an
    /// entry that is not a host.
    pub fn new(token: Option<&str>, allowed_hosts: Option<&str>) -> Result<Self, String> {
        Ok(Self {
            token: token.map(|t| checked_token(t.as_bytes())).transpose()?,
            allowed_hosts: allowed_hosts.map(parse_allowed_hosts).transpose()?,
        })
    }

    /// The configured checks. `token_file` is the merged setting; the rest is
    /// environment only.
    ///
    /// Every configured but unusable source is an error, an empty one
    /// included, so that a mistake never leaves the server open.
    pub(crate) fn load(token_file: Option<&str>) -> Result<Self, String> {
        Self::load_from(
            token_file,
            std::env::var_os(TOKEN_ENV),
            std::env::var_os(ALLOWED_HOSTS_ENV),
        )
    }

    fn load_from(
        token_file: Option<&str>,
        token_env: Option<OsString>,
        allowed_hosts: Option<OsString>,
    ) -> Result<Self, String> {
        let token = if let Some(path) = token_file {
            let token = read_token_file(&expand_tilde(path))
                .map_err(|e| format!("auth token file `{}`: {e}", escape_printable(path)))?;
            tracing::info!(
                "bearer token required on TCP, read from `{}`",
                escape_printable(path)
            );
            Some(token)
        } else if let Some(value) = token_env {
            let token = checked_token(value.as_encoded_bytes())
                .map_err(|e| format!("environment variable {TOKEN_ENV}: {e}"))?;
            tracing::info!("bearer token required on TCP, read from the environment");
            Some(token)
        } else {
            None
        };
        let allowed_hosts = allowed_hosts
            .as_deref()
            .map(OsStr::to_string_lossy)
            // As for the other settings, an empty line in an environment file
            // is not a value.
            .filter(|hosts| !hosts.trim().is_empty())
            .map(|hosts| parse_allowed_hosts(&hosts))
            .transpose()
            .map_err(|e| format!("environment variable {ALLOWED_HOSTS_ENV}: {e}"))?;
        if let Some(hosts) = &allowed_hosts {
            tracing::info!("Host allowlist active on TCP, {} entries", hosts.len());
        }
        Ok(Self {
            token,
            allowed_hosts,
        })
    }

    pub(crate) fn requires_token(&self) -> bool {
        self.token.is_some()
    }

    fn accepts_credentials(&self, headers: &HeaderMap) -> bool {
        let Some(expected) = &self.token else {
            return true;
        };
        let mut values = headers.get_all(header::AUTHORIZATION).iter();
        let (Some(value), None) = (values.next(), values.next()) else {
            return false;
        };
        bearer_token(value.as_bytes()).is_some_and(|token| token.ct_eq(expected).into())
    }

    /// The host is the one in the request target when the client sent a full
    /// URL there, and the `Host` header otherwise (RFC 9112, section 3.2). A
    /// request that names no host, or more than one, is not accepted.
    fn accepts_host(&self, request: &Request) -> bool {
        let Some(allowed) = &self.allowed_hosts else {
            return true;
        };
        let requested = if let Some(authority) = request.uri().authority() {
            HostPort::parse(authority.as_str())
        } else {
            let mut values = request.headers().get_all(header::HOST).iter();
            let (Some(value), None) = (values.next(), values.next()) else {
                return false;
            };
            value.to_str().ok().and_then(HostPort::parse)
        };
        requested.is_some_and(|requested| allowed.iter().any(|entry| entry.covers(&requested)))
    }
}

/// Middleware that answers for the handler when a check fails. The refusals
/// say nothing about the request, and are logged at `debug` only because the
/// client decides how many there are.
pub(crate) async fn admit(
    State(admission): State<Admission>,
    request: Request,
    next: Next,
) -> Response {
    if !admission.accepts_host(&request) {
        tracing::debug!("request refused: its host is not in {ALLOWED_HOSTS_ENV}");
        return (
            StatusCode::MISDIRECTED_REQUEST,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            "This server does not answer for the requested host.\n",
        )
            .into_response();
    }
    if !admission.accepts_credentials(request.headers()) {
        tracing::debug!("request refused: no valid bearer token");
        return (
            StatusCode::UNAUTHORIZED,
            [
                (header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer")),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            ],
            "A valid bearer token is required.\n",
        )
            .into_response();
    }
    next.run(request).await
}

/// The token in an `Authorization` value. The scheme is case-insensitive (RFC
/// 9110, section 11.1).
fn bearer_token(value: &[u8]) -> Option<&[u8]> {
    const SCHEME: &[u8] = b"Bearer";
    let (scheme, rest) = value.split_at_checked(SCHEME.len())?;
    let token = rest.trim_ascii_start();
    (scheme.eq_ignore_ascii_case(SCHEME) && token.len() < rest.len()).then_some(token)
}

/// `token` without surrounding whitespace, if a client can send it. The errors
/// do not repeat any of it.
fn checked_token(token: &[u8]) -> Result<Arc<[u8]>, String> {
    let token = token.trim_ascii();
    if token.is_empty() {
        return Err("the token is empty".to_string());
    }
    if !token.iter().all(u8::is_ascii_graphic) {
        return Err(
            "the token must be one line of printable ASCII characters without spaces".to_string(),
        );
    }
    Ok(token.into())
}

/// Read a token file that only its owner can access. Everything is checked on
/// the opened file, so replacing the path in between has no effect, and a
/// symlink is as good as the file it leads to.
fn read_token_file(path: &Path) -> Result<Arc<[u8]>, String> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Opening a FIFO would otherwise wait for a writer.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|e| e.to_string())?;
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file() {
        return Err("must be a regular file".to_string());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = metadata.mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(format!(
                "its mode {mode:04o} gives access to other users; use chmod 600"
            ));
        }
        check_owner(metadata.uid(), effective_uid())?;
    }
    let mut contents = Vec::new();
    file.take(MAX_TOKEN_FILE_BYTES + 1)
        .read_to_end(&mut contents)
        .map_err(|e| e.to_string())?;
    if contents.len() as u64 > MAX_TOKEN_FILE_BYTES {
        return Err(format!("larger than {MAX_TOKEN_FILE_BYTES} bytes"));
    }
    checked_token(&contents)
}

/// Another owner could change the token, whatever the mode says.
#[cfg(unix)]
fn check_owner(owner: u32, euid: u32) -> Result<(), String> {
    if owner == 0 || owner == euid {
        return Ok(());
    }
    Err(format!(
        "it belongs to uid {owner}, not to root or uid {euid}, which all-smi runs as"
    ))
}

/// A host and an optional port, in a form that compares equal for every
/// spelling of the same host.
#[derive(Debug, PartialEq, Eq)]
struct HostPort {
    /// Lowercase name or IPv4 address, or an IPv6 address in canonical form
    /// without brackets.
    host: String,
    port: Option<u16>,
}

impl HostPort {
    /// Parse `host`, `host:port`, `[v6]` or `[v6]:port`.
    fn parse(value: &str) -> Option<Self> {
        let (host, rest) = if let Some(value) = value.strip_prefix('[') {
            let (address, rest) = value.split_once(']')?;
            (address.parse::<Ipv6Addr>().ok()?.to_string(), rest)
        } else {
            let (name, rest) = value.split_at(value.find(':').unwrap_or(value.len()));
            let valid = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_');
            if name.is_empty() || !name.bytes().all(valid) {
                return None;
            }
            (name.to_ascii_lowercase(), rest)
        };
        let port = match rest {
            // A colon without a port is valid and means the default port.
            "" | ":" => None,
            rest => {
                let digits = rest.strip_prefix(':')?;
                if !digits.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                Some(digits.parse().ok()?)
            }
        };
        Some(Self { host, port })
    }

    /// Whether this allowlist entry admits `requested`. Without a port it
    /// admits every port. A request without one means port 80.
    fn covers(&self, requested: &Self) -> bool {
        self.host == requested.host
            && self
                .port
                .is_none_or(|port| port == requested.port.unwrap_or(80))
    }
}

fn parse_allowed_hosts(value: &str) -> Result<Arc<[HostPort]>, String> {
    let entries = value
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            // An IPv6 address is unambiguous here without its brackets.
            let bare = entry.parse::<Ipv6Addr>().ok().map(|address| HostPort {
                host: address.to_string(),
                port: None,
            });
            bare.or_else(|| HostPort::parse(entry)).ok_or_else(|| {
                format!(
                    "`{}` is not a host or host:port value",
                    entry.escape_debug()
                )
            })
        })
        .collect::<Result<Arc<[_]>, _>>()?;
    if entries.is_empty() {
        return Err("it lists no host".to_string());
    }
    Ok(entries)
}

#[cfg(test)]
#[path = "admission_tests.rs"]
mod tests;
