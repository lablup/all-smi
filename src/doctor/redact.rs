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

//! Regex-based scrubbing of hostnames, IP addresses, MAC addresses, local
//! usernames, and kernel pointers. Applied by default to every bundle file
//! and to the top-level report unless `--include-identifiers` is set.
//!
//! URL credentials are a separate case: [`scrub_credentials`] removes them
//! whatever the options say, and [`scrub_text`] is the pair every report and
//! bundle entry goes through.

use std::sync::OnceLock;

use regex::Regex;

/// Replacement strings used in redacted output.
pub const REDACT_HOST: &str = "<hostname>";
pub const REDACT_IPV4: &str = "<ipv4>";
pub const REDACT_IPV6: &str = "<ipv6>";
pub const REDACT_MAC: &str = "<mac>";
pub const REDACT_USER: &str = "<user>";
pub const REDACT_KPTR: &str = "<kernel-ptr>";

fn ipv4_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // Match dotted-quad with each octet 0-255. Anchored with word
        // boundaries so we don't eat fragments of version numbers.
        Regex::new(
            r"\b(?:(?:25[0-5]|2[0-4][0-9]|1[0-9]{2}|[1-9]?[0-9])\.){3}(?:25[0-5]|2[0-4][0-9]|1[0-9]{2}|[1-9]?[0-9])\b",
        )
        .expect("ipv4 regex must compile")
    })
}

fn ipv6_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // Lenient IPv6 matcher covering the common shapes (full, :: compressed,
        // trailing ::1, embedded IPv4 of the form ::ffff:a.b.c.d). Avoids
        // consuming bare "::" in comments.
        Regex::new(
            r"\b(?:[0-9A-Fa-f]{1,4}:){7}[0-9A-Fa-f]{1,4}\b|\b(?:[0-9A-Fa-f]{1,4}:){1,7}:(?:[0-9A-Fa-f]{1,4})?\b|\b::(?:[0-9A-Fa-f]{1,4}:){0,6}[0-9A-Fa-f]{1,4}\b|\bfe80::[0-9A-Fa-f:]+\b",
        )
        .expect("ipv6 regex must compile")
    })
}

fn mac_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\b(?:[0-9A-Fa-f]{2}[:-]){5}[0-9A-Fa-f]{2}\b").expect("mac regex must compile")
    })
}

fn kptr_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // Match kernel address shapes dmesg emits when `kptr_restrict`
        // is loose. Two alternatives:
        //
        // 1. Canonical high-half 64-bit kernel addresses (x86_64 / arm64
        //    `ffff...` / `ffffffff...`). 13+ leading `f` hex digits.
        // 2. Generic `0x`-prefixed addresses of 8 to 16 hex digits —
        //    covers 32-bit kernels, module load addresses, paravirt
        //    pointers, and KASAN shadow offsets.
        //
        // A bare 8-16 hex digit run without the `0x` prefix would catch
        // too many unrelated sequences (version strings, checksums), so
        // the generic branch intentionally requires the `0x` anchor.
        Regex::new(r"(?i)\bf{4,}[0-9a-f]{8,12}\b|\b0x[0-9a-fA-F]{8,16}\b")
            .expect("kptr regex must compile")
    })
}

fn url_userinfo_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // Two shapes. Userinfo that runs to the last `@` of the authority,
        // which ends at the first `/`, `?` or `#`. And a password with one of
        // those three unescaped: `user:X...@`, where X has a non-digit before
        // the delimiter and so cannot be a port. `[` starts an IPv6 host.
        Regex::new(
            r"(?i)([a-z][a-z0-9+.\-]*://)(?:[^\s/?#]*@|[^\s/?#:\[]*:[^\s/?#]*[^\s/?#0-9][^\s/?#]*[/?#]\S*@)",
        )
        .expect("url userinfo regex must compile")
    })
}

/// Account names that reports also use as words: vendors, distributions and
/// this program.
const VOCABULARY_NAMES: &[&str] = &["nvidia", "amd", "intel", "ubuntu", "linux", "all-smi"];

fn is_vocabulary(name: &str) -> bool {
    VOCABULARY_NAMES
        .iter()
        .any(|word| word.eq_ignore_ascii_case(name))
}

/// One pattern for all `names`, which must not be empty, after `prefix`.
/// Longer names come first so `alice.smith` is replaced whole when `alice` is
/// listed too.
fn username_token(prefix: &str, mut names: Vec<&str>) -> Regex {
    names.sort_by_key(|name| std::cmp::Reverse(name.len()));
    let names: Vec<String> = names.into_iter().map(regex::escape).collect();
    // Case-insensitive matches the same rationale as hostname_token —
    // log lines and `/etc/passwd` commentary vary on case.
    Regex::new(&format!(r"(?i){prefix}\b(?:{})\b", names.join("|")))
        .expect("username regex must compile")
}

fn hostname_token(name: &str) -> Regex {
    // Case-insensitive so tool output that uppercases (Windows `uname`,
    // macOS `scutil`, BIOS strings) still triggers the scrubbing.
    Regex::new(&format!(r"(?i)\b{}\b", regex::escape(name))).expect("hostname regex must compile")
}

/// Options controlling what [`scrub`] replaces.
#[derive(Clone, Debug)]
pub struct RedactOptions {
    /// Detected hostname; matched verbatim and replaced with [`REDACT_HOST`].
    pub hostname: Option<String>,
    /// Detected local username; matched verbatim and replaced with
    /// [`REDACT_USER`].
    pub username: Option<String>,
    /// Further names of the same person, replaced like `username`. Under
    /// `sudo`, `username` is `root` while the invoking user still shows in
    /// `SUDO_USER` and in the path of `HOME` (issue #566). A name that is
    /// also a word in reports, such as `nvidia`, is replaced only after `/`
    /// or `=`.
    pub extra_usernames: Vec<String>,
    /// When `true`, kernel addresses of the form `ffff...` (e.g. dmesg
    /// output on hosts with `kptr_restrict=0`) are scrubbed to
    /// [`REDACT_KPTR`]. The default is `true` so bundles are safe to
    /// upload even on permissive kernels.
    pub scrub_kernel_pointers: bool,
    /// Convenience knob: when `false`, [`scrub`] returns its input
    /// unchanged. Set to `false` under `--include-identifiers`.
    pub enabled: bool,
}

impl Default for RedactOptions {
    fn default() -> Self {
        Self {
            hostname: std::env::var("HOSTNAME")
                .ok()
                .or_else(hostname_from_libc)
                .filter(|h| !h.is_empty()),
            ..Self::for_user(
                std::env::var("USER")
                    .ok()
                    .or_else(|| std::env::var("LOGNAME").ok()),
                std::env::var("SUDO_USER").ok(),
                std::env::var("HOME").ok(),
            )
        }
    }
}

impl RedactOptions {
    /// Default options without a hostname, for the given values of `USER`
    /// (or `LOGNAME`), `SUDO_USER` and `HOME`.
    fn for_user(user: Option<String>, sudo_user: Option<String>, home: Option<String>) -> Self {
        let username = user.filter(|u| !u.is_empty());
        // Only below a home root: the last part of `/var/lib/app` or
        // `/workspace` is no user name.
        let home_name = home.as_deref().and_then(|home| {
            let home = std::path::Path::new(home);
            let parent = home.parent()?;
            ["/home", "/Users", "/var/home"]
                .iter()
                .any(|root| parent == std::path::Path::new(root))
                .then(|| home.file_name())
                .flatten()
                .map(|name| name.to_string_lossy().into_owned())
        });
        let mut extra_usernames: Vec<String> = Vec::new();
        for name in [sudo_user, home_name].into_iter().flatten() {
            // `root` names nobody, and reports use the word.
            if !name.is_empty()
                && name != "root"
                && Some(&name) != username.as_ref()
                && !extra_usernames.contains(&name)
            {
                extra_usernames.push(name);
            }
        }
        Self {
            hostname: None,
            username,
            extra_usernames,
            scrub_kernel_pointers: true,
            enabled: true,
        }
    }

    /// Build an options struct that performs no substitutions. Used when
    /// `--include-identifiers` is set.
    pub fn passthrough() -> Self {
        Self {
            hostname: None,
            username: None,
            extra_usernames: Vec::new(),
            scrub_kernel_pointers: false,
            enabled: false,
        }
    }
}

fn hostname_from_libc() -> Option<String> {
    // The `whoami` crate's `hostname()` already wraps the libc syscall and
    // returns a Result; map the error case to `None` so callers can fall
    // back to the `HOSTNAME` env var.
    whoami::hostname().ok().filter(|h| !h.is_empty())
}

/// Replace the userinfo of every `scheme://userinfo@host` in `text`.
///
/// Takes no options on purpose. `--include-identifiers` opts back in to
/// hostnames, addresses and usernames, never to credentials.
pub(crate) fn scrub_credentials(text: &str) -> String {
    url_userinfo_re().replace_all(text, "${1}***@").into_owned()
}

/// Everything a report or bundle text goes through before it is shown or
/// written: [`scrub_credentials`], then [`scrub`].
pub(crate) fn scrub_text(text: &str, opts: &RedactOptions) -> String {
    scrub(&scrub_credentials(text), opts)
}

/// Scrub identifiers out of `input` according to `opts`. When
/// `opts.enabled` is false, `input` is returned unchanged (cheap clone).
pub fn scrub(input: &str, opts: &RedactOptions) -> String {
    if !opts.enabled {
        return input.to_string();
    }

    let mut out = input.to_string();

    // Hostname and username substitutions first so the later regexes don't
    // partially collide with them (a hostname can contain digits that look
    // like fragments of an address).
    if let Some(ref host) = opts.hostname
        && !host.is_empty()
    {
        out = hostname_token(host)
            .replace_all(&out, REDACT_HOST)
            .into_owned();
    }
    let (vocabulary, extra): (Vec<&str>, Vec<&str>) = opts
        .extra_usernames
        .iter()
        .map(String::as_str)
        .filter(|user| !user.is_empty())
        .partition(|user| is_vocabulary(user));
    let users: Vec<&str> = opts
        .username
        .as_deref()
        .filter(|user| !user.is_empty())
        .into_iter()
        .chain(extra)
        .collect();
    if !users.is_empty() {
        out = username_token("", users)
            .replace_all(&out, REDACT_USER)
            .into_owned();
    }
    if !vocabulary.is_empty() {
        out = username_token("([/=])", vocabulary)
            .replace_all(&out, format!("${{1}}{REDACT_USER}"))
            .into_owned();
    }

    out = ipv6_re().replace_all(&out, REDACT_IPV6).into_owned();
    out = ipv4_re().replace_all(&out, REDACT_IPV4).into_owned();
    out = mac_re().replace_all(&out, REDACT_MAC).into_owned();
    if opts.scrub_kernel_pointers {
        out = kptr_re().replace_all(&out, REDACT_KPTR).into_owned();
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_ipv4_plain() {
        let opts = RedactOptions {
            hostname: None,
            username: None,
            extra_usernames: Vec::new(),
            ..RedactOptions::default()
        };
        let got = scrub("link 192.168.1.42 is up", &opts);
        assert!(got.contains(REDACT_IPV4));
        assert!(!got.contains("192.168.1.42"));
    }

    #[test]
    fn scrub_mac() {
        let opts = RedactOptions {
            hostname: None,
            username: None,
            extra_usernames: Vec::new(),
            ..RedactOptions::default()
        };
        let got = scrub("ether 02:42:ac:11:00:02 brd", &opts);
        assert!(got.contains(REDACT_MAC));
    }

    #[test]
    fn scrub_username() {
        let opts = RedactOptions {
            hostname: None,
            username: Some("alice".to_string()),
            extra_usernames: Vec::new(),
            ..RedactOptions::default()
        };
        let got = scrub("/home/alice/logs", &opts);
        assert!(got.contains(REDACT_USER));
        assert!(!got.contains("/alice/"));
    }

    #[test]
    fn scrub_kernel_pointer() {
        let opts = RedactOptions {
            hostname: None,
            username: None,
            extra_usernames: Vec::new(),
            ..RedactOptions::default()
        };
        let got = scrub("fault at ffff8abc12345678 (oops)", &opts);
        assert!(got.contains(REDACT_KPTR));
    }

    #[test]
    fn passthrough_skips_work() {
        let opts = RedactOptions::passthrough();
        let input = "host alice 10.0.0.1";
        assert_eq!(scrub(input, &opts), input);
    }

    #[test]
    fn scrub_hostname_is_case_insensitive() {
        let opts = RedactOptions {
            hostname: Some("myserver".to_string()),
            username: None,
            extra_usernames: Vec::new(),
            ..RedactOptions::default()
        };
        let got = scrub("visit MYSERVER or MyServer now", &opts);
        assert!(got.contains(REDACT_HOST));
        assert!(!got.contains("MYSERVER"));
        assert!(!got.contains("MyServer"));
    }

    #[test]
    fn scrub_username_is_case_insensitive() {
        let opts = RedactOptions {
            hostname: None,
            username: Some("alice".to_string()),
            extra_usernames: Vec::new(),
            ..RedactOptions::default()
        };
        let got = scrub("ALICE logged in", &opts);
        assert!(got.contains(REDACT_USER));
        assert!(!got.contains("ALICE"));
    }

    #[test]
    fn scrub_kernel_pointer_canonical() {
        let opts = RedactOptions {
            hostname: None,
            username: None,
            extra_usernames: Vec::new(),
            ..RedactOptions::default()
        };
        let got = scrub("fault at ffff8abc12345678 (oops)", &opts);
        assert!(got.contains(REDACT_KPTR));
    }

    #[test]
    fn scrub_kernel_pointer_0x_prefixed() {
        let opts = RedactOptions {
            hostname: None,
            username: None,
            extra_usernames: Vec::new(),
            ..RedactOptions::default()
        };
        let got = scrub("module loaded at 0xffffffffc08a0000 (end)", &opts);
        assert!(got.contains(REDACT_KPTR));
    }

    #[test]
    fn scrub_kernel_pointer_leaves_version_strings_alone() {
        // A kernel version like `5.15.0-89` should not be partially
        // redacted by the kptr regex. The 0x-prefixed alt requires an
        // 8-char minimum so bare `0xab12cd` should also be untouched.
        let opts = RedactOptions {
            hostname: None,
            username: None,
            extra_usernames: Vec::new(),
            ..RedactOptions::default()
        };
        let got = scrub("kernel 5.15.0-89-generic", &opts);
        assert!(!got.contains(REDACT_KPTR));
    }

    /// A PCI BDF must survive redaction intact.
    ///
    /// `0000:03:00.0` is colon-separated hex, which is the shape both the
    /// IPv6 and the MAC matcher hunt for. A mangled BDF would make the
    /// `level_zero.devices` check useless in the exact situation it exists
    /// for, since the operator would be told a device is visible but not
    /// which one.
    #[test]
    fn a_pci_bdf_survives_redaction() {
        let opts = RedactOptions {
            hostname: None,
            username: None,
            extra_usernames: Vec::new(),
            ..Default::default()
        };
        for bdf in [
            "0000:03:00.0",
            "0000:00:02.0",
            "10de:01:00.1",
            "2 device(s) visible to Sysman (0000:03:00.0, 0000:04:00.0)",
        ] {
            assert_eq!(scrub(bdf, &opts), bdf, "redaction mangled {bdf:?}");
        }
    }

    #[test]
    fn credentials_in_urls_are_scrubbed_without_options() {
        for (text, expected) in [
            (
                "http://user:pass@node:9090: unreachable",
                "http://***@node:9090: unreachable",
            ),
            // A raw `@` in the password, and an upper-case scheme.
            (
                "A=http://a:9090 HTTPS://u:one@two@b:9443/x",
                "A=http://a:9090 HTTPS://***@b:9443/x",
            ),
            // Without a space between them, two URLs may read as one with a
            // `/` in its password. That hides a host, never a credential.
            ("http://a:9090,http://u:pass@b:9443", "http://***@b:9443"),
            // An unescaped delimiter in the password.
            (
                "GET http://user:pa/ss@node:9090/m failed",
                "GET http://***@node:9090/m failed",
            ),
            ("https://user:1p?a#b@node", "https://***@node"),
            // A port or an IPv6 host before an `@` in the path.
            ("https://node:9090/a@b", "https://node:9090/a@b"),
            (
                "https://[2001:db8::1]:9090/a@b",
                "https://[2001:db8::1]:9090/a@b",
            ),
            // No userinfo: an `@` in a path, in a query, or in plain text.
            ("https://node/a@b?c=d@e", "https://node/a@b?c=d@e"),
            ("mail a@b.example", "mail a@b.example"),
        ] {
            assert_eq!(scrub_credentials(text), expected);
            assert_eq!(scrub_text(text, &RedactOptions::passthrough()), expected);
        }
    }

    #[test]
    fn the_invoking_user_is_scrubbed_under_sudo() {
        let value = |s: &str| Some(s.to_string());
        let opts = RedactOptions::for_user(value("root"), value("alice"), value("/home/alice"));
        assert_eq!(opts.extra_usernames, vec!["alice".to_string()]);
        let got = scrub("HOME=/home/alice\nSUDO_USER=alice\n", &opts);
        assert!(!got.contains("alice"), "{got}");

        // Either source is enough, and a longer home name goes as a whole.
        let opts = RedactOptions::for_user(value("alice"), None, value("/home/alice.smith/"));
        assert_eq!(scrub("/home/alice.smith/x", &opts), "/home/<user>/x");

        // Nothing to add when they name the same user, or root.
        let opts = RedactOptions::for_user(value("alice"), value("alice"), value("/home/alice"));
        assert!(opts.extra_usernames.is_empty());
        let opts = RedactOptions::for_user(None, None, value("/root"));
        assert!(opts.extra_usernames.is_empty());
    }

    #[test]
    fn only_a_directory_below_a_home_root_names_a_user() {
        for (home, expected) in [
            ("/home/alice", Some("alice")),
            ("/Users/alice", Some("alice")),
            ("/var/home/alice", Some("alice")),
            ("/var/lib/app", None),
            ("/workspace", None),
            ("/", None),
            ("", None),
        ] {
            let opts = RedactOptions::for_user(None, None, Some(home.to_string()));
            assert_eq!(
                opts.extra_usernames.first().map(String::as_str),
                expected,
                "{home}"
            );
        }
    }

    /// `sudo` from an account called `nvidia` must not blank out the vendor.
    #[test]
    fn an_account_named_like_a_vendor_is_scrubbed_in_paths_only() {
        let opts = RedactOptions::for_user(
            Some("root".to_string()),
            Some("nvidia".to_string()),
            Some("/home/nvidia".to_string()),
        );
        assert_eq!(
            scrub(
                "HOME=/home/nvidia SUDO_USER=nvidia: NVIDIA driver, nvidia-smi",
                &opts
            ),
            "HOME=/home/<user> SUDO_USER=<user>: NVIDIA driver, nvidia-smi"
        );
    }
}
