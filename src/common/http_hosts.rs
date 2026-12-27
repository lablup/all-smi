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

use thiserror::Error;
use url::{Host, Url};

/// Most remote hosts accepted from `--hosts`, from a hostfile, and from both
/// together.
pub(crate) const MAX_REMOTE_HOSTS: usize = 1000;

/// An invalid HTTP remote endpoint, or a list with too many of them.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct HttpHostError {
    message: String,
    reason: String,
}

impl HttpHostError {
    fn new(value: &str, reason: impl Into<String>) -> Self {
        Self::quoting(&redact_target_userinfo(value), reason.into())
    }

    /// `shown` must not contain credentials.
    fn quoting(shown: &str, reason: String) -> Self {
        let shown = if shown.is_empty() { "<empty>" } else { shown };
        Self {
            message: format!("invalid remote host {shown:?}: {reason}"),
            reason,
        }
    }
}

/// Split a host list on commas, trim each element, and validate every endpoint.
///
/// Whitespace-separated CLI values already arrive as separate vector elements,
/// so applying comma splitting to each element supports whitespace, comma, and
/// mixed invocations while preserving the operator's ordering and explicit
/// scheme spelling.
///
/// More than 1000 entries are an error.
pub fn normalize_http_hosts(hosts: &[String]) -> Result<Vec<String>, HttpHostError> {
    let mut normalized = Vec::new();

    for raw in hosts {
        for (position, element) in raw.split(',').enumerate() {
            let host = element.trim();
            if host.is_empty() {
                return Err(HttpHostError::new(
                    raw.trim(),
                    "host list contains an empty entry",
                ));
            }
            if normalized.len() == MAX_REMOTE_HOSTS {
                let reason = format!("the host list has more than {MAX_REMOTE_HOSTS} entries");
                return Err(HttpHostError {
                    message: reason.clone(),
                    reason,
                });
            }
            if let Err(error) = parse_http_host_url(host) {
                if !raw.contains('@') {
                    return Err(error);
                }
                // The entry may be a piece of a password with a comma in it.
                let list = redact_host_list(raw);
                let shown = list.split(',').nth(position).unwrap_or(REDACTED_HOST);
                return Err(HttpHostError::quoting(shown, error.reason));
            }
            normalized.push(host.to_string());
        }
    }

    Ok(normalized)
}

/// Parse one endpoint without performing DNS lookup or any network I/O.
pub(crate) fn parse_http_host_url(host: &str) -> Result<Url, HttpHostError> {
    if let Some((prefix, _)) = host.split_once(':')
        && matches!(prefix.to_ascii_lowercase().as_str(), "http" | "https")
        && !host.contains("://")
    {
        return Err(HttpHostError::new(
            host,
            "malformed URL: HTTP and HTTPS schemes must be followed by `://`",
        ));
    }

    let candidate = if let Some((scheme, remainder)) = host.split_once("://") {
        if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") {
            return Err(HttpHostError::new(
                host,
                // With an `@`, this may be the start of a credential.
                if host.contains('@') && scheme_prefix_len(host) == 0 {
                    "unsupported scheme; expected http or https".to_string()
                } else {
                    format!("unsupported scheme `{scheme}`; expected http or https")
                },
            ));
        }
        if remainder.is_empty() {
            return Err(HttpHostError::new(host, "missing host"));
        }
        host.to_string()
    } else {
        format!("http://{host}")
    };

    let url = Url::parse(&candidate)
        .map_err(|error| HttpHostError::new(host, format!("malformed URL: {error}")))?;

    if !matches!(url.scheme(), "http" | "https") {
        return Err(HttpHostError::new(
            host,
            format!(
                "unsupported scheme `{}`; expected http or https",
                url.scheme()
            ),
        ));
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err(HttpHostError::new(host, "missing host"));
    }
    if url.port() == Some(0) {
        return Err(HttpHostError::new(host, "port must be between 1 and 65535"));
    }

    Ok(url)
}

/// True when a bearer token may be sent to `url`: HTTPS, or a loopback host
/// (`localhost`, 127.0.0.0/8, `::1`).
///
/// Reads the parsed host, so neither user info nor a name that merely starts
/// with a loopback name or address passes. Anything else, such as an
/// IPv4-mapped address or `localhost.`, counts as not safe.
pub(crate) fn token_transport_is_safe(url: &Url) -> bool {
    url.scheme() == "https"
        || match url.host() {
            Some(Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        }
}

/// Return the scheme-less endpoint identifier used by remote-view tabs,
/// connection status, and parsed device rows.
///
/// Callers pass values that have already gone through
/// [`normalize_http_hosts`]. Keeping the conversion here, beside the URL
/// parser, prevents the transport and UI layers from inventing subtly
/// different identifiers for explicit `http://` / `https://` endpoints.
pub(crate) fn http_host_identifier(host: &str) -> String {
    parse_http_host_url(host)
        .map(|url| url[url::Position::BeforeHost..url::Position::AfterPort].to_string())
        // NetworkClient also creates a failure status for malformed inputs.
        // Preserve the original value in that defensive path so the error is
        // still attributable even though normal startup validation rejects it.
        .unwrap_or_else(|_| host.to_string())
}

/// Strip any `userinfo` component (credentials of the form
/// `scheme://user:pass@host/...`) from a URL for logs and reports.
///
/// Only the textual prefix is inspected, so this works for any scheme
/// regardless of whether the URL is otherwise valid. When no userinfo is
/// present the input is returned verbatim.
pub(crate) fn redact_url_userinfo(url: &str) -> String {
    // Find the `://` boundary; anything before that is the scheme.
    let Some(scheme_end) = url.find("://") else {
        return url.to_string();
    };
    let (scheme, after_scheme) = url.split_at(scheme_end + 3);
    // Userinfo ends at the last `@` before the first path separator (`/`,
    // `?`, `#`), as URL parsers read it: a password may contain a raw `@`,
    // and an `@` inside a path or query string is not userinfo.
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    match after_scheme[..authority_end].rfind('@') {
        Some(at) => format!("{scheme}***{}", &after_scheme[at..]),
        None => url.to_string(),
    }
}

/// Length of the `scheme://` prefix of `target`, 0 when it has none. A scheme
/// with a missing slash (`http:/`) counts too.
fn scheme_prefix_len(target: &str) -> usize {
    let Some((scheme, rest)) = target.split_once(':') else {
        return 0;
    };
    let slashes = rest.len() - rest.trim_start_matches('/').len();
    let is_scheme = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'));
    if is_scheme && slashes > 0 {
        scheme.len() + 1 + slashes
    } else {
        0
    }
}

/// Remove the userinfo of a remote target, with or without a scheme
/// (`user:pass@host:9090`), before it is shown.
///
/// Errs on the side of hiding: everything up to the last `@` goes, wherever
/// that is. A password with an unescaped `/`, `?` or `#` ends the authority
/// early for a URL parser, so [`redact_url_userinfo`] would keep it.
pub(crate) fn redact_target_userinfo(raw: &str) -> String {
    match raw.rfind('@') {
        Some(at) => {
            let scheme = &raw[..scheme_prefix_len(raw).min(at)];
            format!("{scheme}***{}", &raw[at..])
        }
        None => raw.to_string(),
    }
}

/// Shown instead of a host list entry that is not a valid target and may be
/// part of a credential.
const REDACTED_HOST: &str = "<redacted:host>";

/// [`redact_target_userinfo`] for a comma-separated host list.
///
/// A password containing a comma is split across entries. The pieces before
/// the one with the `@` look like `user:pa` or a bare word, so they are
/// replaced too when the entry with the `@` has no `:` of its own in front of
/// it. So is any other entry that does not parse and contains a `:`.
pub(crate) fn redact_host_list(list: &str) -> String {
    let entries: Vec<&str> = list.split(',').map(str::trim).collect();
    let mut shown: Vec<String> = Vec::with_capacity(entries.len());
    for (i, entry) in entries.iter().enumerate() {
        let start = scheme_prefix_len(entry);
        let rest = &entry[start..];
        match rest.rfind('@') {
            Some(at) => {
                if !rest[..at].contains(':') {
                    // The nearest earlier `user:...` without an `@`.
                    let head = entries[..i]
                        .iter()
                        .rposition(|e| e.contains('@') || e[scheme_prefix_len(e)..].contains(':'))
                        .filter(|&k| !entries[k].contains('@'));
                    if let Some(head) = head {
                        for part in &mut shown[head..] {
                            *part = REDACTED_HOST.to_string();
                        }
                    }
                }
                shown.push(redact_target_userinfo(entry));
            }
            None if rest.contains(':') && parse_http_host_url(entry).is_err() => {
                shown.push(REDACTED_HOST.to_string());
            }
            None => shown.push(entry.to_string()),
        }
    }
    shown.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn accepts_whitespace_comma_and_mixed_lists_in_order() {
        assert_eq!(
            normalize_http_hosts(&strings(&["host-a:9090", "host-b:9090"])).unwrap(),
            strings(&["host-a:9090", "host-b:9090"])
        );
        assert_eq!(
            normalize_http_hosts(&strings(&["host-a:9090,host-b:9090"])).unwrap(),
            strings(&["host-a:9090", "host-b:9090"])
        );
        assert_eq!(
            normalize_http_hosts(&strings(&[
                " host-a:9090, https://host-b:9443 ",
                "http://[2001:db8::1]:9090"
            ]))
            .unwrap(),
            strings(&[
                "host-a:9090",
                "https://host-b:9443",
                "http://[2001:db8::1]:9090"
            ])
        );
    }

    #[test]
    fn rejects_empty_elements() {
        for input in [
            "",
            ",host-a:9090",
            "host-a:9090,,host-b:9090",
            "host-a:9090,",
        ] {
            let error = normalize_http_hosts(&strings(&[input])).unwrap_err();
            assert!(error.to_string().contains("empty entry"), "{error}");
        }
    }

    #[test]
    fn rejects_invalid_port_and_names_the_value() {
        let error = normalize_http_hosts(&strings(&["host-a:9090,host-b:not-a-port"]))
            .unwrap_err()
            .to_string();
        assert!(error.contains("host-b:not-a-port"), "{error}");
        assert!(error.contains("invalid port"), "{error}");
    }

    #[test]
    fn rejects_unsupported_scheme_missing_host_and_malformed_url() {
        let unsupported = normalize_http_hosts(&strings(&["ftp://host-a:9090"]))
            .unwrap_err()
            .to_string();
        assert!(unsupported.contains("ftp://host-a:9090"), "{unsupported}");
        assert!(unsupported.contains("unsupported scheme"), "{unsupported}");

        let missing = normalize_http_hosts(&strings(&["http://"]))
            .unwrap_err()
            .to_string();
        assert!(missing.contains("http://"), "{missing}");
        assert!(missing.contains("missing host"), "{missing}");

        let malformed = normalize_http_hosts(&strings(&["http://[2001:db8::1"]))
            .unwrap_err()
            .to_string();
        assert!(malformed.contains("http://[2001:db8::1"), "{malformed}");
        assert!(malformed.contains("malformed URL"), "{malformed}");

        let missing_slashes = normalize_http_hosts(&strings(&["https:/host-a:9090"]))
            .unwrap_err()
            .to_string();
        assert!(
            missing_slashes.contains("https:/host-a:9090"),
            "{missing_slashes}"
        );
        assert!(
            missing_slashes.contains("must be followed by `://`"),
            "{missing_slashes}"
        );
    }

    #[test]
    fn preserves_https_and_accepts_unreachable_or_bracketed_ipv6_hosts() {
        let hosts = normalize_http_hosts(&strings(&[
            "https://does-not-exist.invalid:9443",
            "[2001:db8::2]:9090",
        ]))
        .unwrap();
        assert_eq!(
            hosts,
            strings(&["https://does-not-exist.invalid:9443", "[2001:db8::2]:9090"])
        );
        assert_eq!(parse_http_host_url(&hosts[0]).unwrap().scheme(), "https");
    }

    #[test]
    fn endpoint_identifier_is_stable_across_schemes_and_paths() {
        assert_eq!(http_host_identifier("http://node-a:9090"), "node-a:9090");
        assert_eq!(
            http_host_identifier("https://node-a:9090/ignored/path"),
            "node-a:9090"
        );
        assert_eq!(http_host_identifier("node-a:9090"), "node-a:9090");
        assert_eq!(
            http_host_identifier("http://[2001:db8::1]:9090"),
            "[2001:db8::1]:9090"
        );
    }

    #[test]
    fn redact_url_userinfo_strips_basic_auth() {
        assert_eq!(
            redact_url_userinfo("https://user:pass@hook.example.com/alerts"),
            "https://***@hook.example.com/alerts"
        );
    }

    #[test]
    fn redact_url_userinfo_strips_user_only() {
        assert_eq!(
            redact_url_userinfo("https://token@hook.example.com/"),
            "https://***@hook.example.com/"
        );
    }

    #[test]
    fn redact_url_userinfo_preserves_plain_url() {
        assert_eq!(
            redact_url_userinfo("https://hook.example.com/alerts"),
            "https://hook.example.com/alerts"
        );
    }

    #[test]
    fn redact_url_userinfo_ignores_at_in_path() {
        // `@` that appears only in the path must not be treated as
        // userinfo; the URL should be returned verbatim.
        assert_eq!(
            redact_url_userinfo("https://hook.example.com/path/with@symbol"),
            "https://hook.example.com/path/with@symbol"
        );
    }

    #[test]
    fn redact_url_userinfo_ignores_at_in_query() {
        assert_eq!(
            redact_url_userinfo("https://hook.example.com/alerts?email=a@b"),
            "https://hook.example.com/alerts?email=a@b"
        );
    }

    #[test]
    fn redact_url_userinfo_handles_missing_scheme() {
        // Malformed inputs are passed through verbatim rather than
        // panicking.
        assert_eq!(redact_url_userinfo("hook.example.com"), "hook.example.com");
    }

    #[test]
    fn redact_url_userinfo_strips_a_password_with_a_raw_at_sign() {
        assert_eq!(
            redact_url_userinfo("https://user:one@two@hook.example.com/alerts"),
            "https://***@hook.example.com/alerts"
        );
    }

    #[test]
    fn redact_target_userinfo_covers_targets_with_and_without_a_scheme() {
        for (raw, expected) in [
            ("http://user:pass@node:9090", "http://***@node:9090"),
            ("user:pass@node:9090", "***@node:9090"),
            ("user:one@two@node:9090/metrics", "***@node:9090/metrics"),
            // Unescaped delimiters in the password, and a malformed scheme.
            ("http://user:pa/ss@node:9090", "http://***@node:9090"),
            ("https://user:pa?s#s@node:9090", "https://***@node:9090"),
            ("user:pa/ss@node:9090", "***@node:9090"),
            ("http:/user:pass@node:9090", "http:/***@node:9090"),
            ("node:9090", "node:9090"),
            ("http://[2001:db8::1]:9090", "http://[2001:db8::1]:9090"),
            // An `@` in a path hides more than needed rather than less.
            ("node:9090/path@x", "***@x"),
        ] {
            assert_eq!(redact_target_userinfo(raw), expected, "{raw}");
        }
    }

    #[test]
    fn redact_host_list_hides_every_part_of_a_credential() {
        for (list, expected) in [
            ("node-a:9090, node-b", "node-a:9090,node-b"),
            (
                "http://user:pass@node-a:9090,user:pass@node-b:9090,node-c:9090",
                "http://***@node-a:9090,***@node-b:9090,node-c:9090",
            ),
            // One password split at its commas.
            (
                "node-a:9090,http://user:pa,ss@node-b:9090",
                "node-a:9090,<redacted:host>,***@node-b:9090",
            ),
            (
                "http://user:12,34,56@node-b:9090,node-c:9090",
                "<redacted:host>,<redacted:host>,***@node-b:9090,node-c:9090",
            ),
            // An entry the host parser rejects.
            ("node-a:9090,user:pass", "node-a:9090,<redacted:host>"),
            ("", ""),
        ] {
            assert_eq!(redact_host_list(list), expected, "{list}");
        }
    }

    #[test]
    fn rejects_more_hosts_than_the_limit() {
        let list = |n: usize| -> Vec<String> { (0..n).map(|i| format!("n{i}:9090")).collect() };
        assert_eq!(normalize_http_hosts(&list(1000)).unwrap().len(), 1000);
        for hosts in [list(1001), vec![list(1001).join(",")]] {
            let error = normalize_http_hosts(&hosts).unwrap_err().to_string();
            assert!(error.contains("more than 1000"), "{error}");
        }
    }

    #[test]
    fn token_is_not_sent_over_cleartext_to_non_loopback() {
        for (host, safe) in [
            ("https://h", true),
            ("http://localhost:1", true),
            ("LOCALHOST:1", true),
            ("http://127.0.0.1:1", true),
            ("127.8.9.10:1", true),
            ("http://[::1]:1", true),
            ("http://10.0.0.1:1", false),
            ("http://example.com", false),
            ("http://0.0.0.0:1", false),
            ("http://localhost.example.com:1", false),
            ("http://127.0.0.1.example.com:1", false),
            ("http://127.0.0.1@example.com:1", false),
            ("http://localhost:1@example.com:1", false),
            ("http://localhost.:1", false),
            ("http://[::ffff:127.0.0.1]:1", false),
            ("http://[::ffff:10.0.0.1]:1", false),
        ] {
            let url = parse_http_host_url(host).unwrap();
            assert_eq!(token_transport_is_safe(&url), safe, "{host}");
        }
    }

    /// Issue #576: errors go to stderr, hostfile warnings, and the TUI.
    #[test]
    fn errors_do_not_quote_credentials() {
        for entry in [
            "http://user:secret@node:bad",
            "user:secret@node:bad",
            "ftp://user:secret@node:1",
            "user:secret://x@node:1",
            "http:/user:secret@node:1",
            "http://user:sec,ret@node:1",
            "http://user:secret,x@node:1",
            "http://user:secret@node:1,,node-b:1",
        ] {
            let error = normalize_http_hosts(&strings(&[entry])).unwrap_err();
            for shown in [error.to_string(), format!("{error:?}")] {
                assert!(!shown.contains("sec"), "{entry}: {shown}");
                assert!(!shown.contains("user"), "{entry}: {shown}");
            }
        }
        let error = parse_http_host_url("http://user:secret@node:bad").unwrap_err();
        assert!(error.to_string().contains("***@node:bad"), "{error}");
    }
}
