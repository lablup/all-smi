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

//! `network.*` checks — only run when `--remote-check` is passed. For each
//! supplied host/URL we perform DNS resolution, TCP reachability, and a
//! best-effort HTTP GET on `/metrics`. All operations are bounded by the
//! per-check 3-second ceiling enforced by the orchestrator.

use std::net::ToSocketAddrs;
use std::time::{Duration, Instant};

use url::Url;

use crate::common::http_hosts::redact_target_userinfo;

use crate::doctor::types::{Check, CheckCtx, CheckResult};

static CHECKS: &[&Check] = &[&DNS, &TCP, &HTTP];

pub fn checks() -> &'static [&'static Check] {
    CHECKS
}

static DNS: Check = Check {
    id: "network.dns",
    title: "DNS resolution for --remote-check targets",
    run: check_dns,
};

static TCP: Check = Check {
    id: "network.tcp",
    title: "TCP reachability for --remote-check targets",
    run: check_tcp,
};

static HTTP: Check = Check {
    id: "network.http",
    title: "HTTP /metrics probe for --remote-check targets",
    run: check_http,
};

/// Port of a target that names none and has no scheme to imply one.
const DEFAULT_PORT: u16 = 9090;

/// Host, port and URL of a target. The scheme may be left out.
fn parse_target(raw: &str) -> Option<(String, u16, Url)> {
    let has_scheme = raw.contains("://");
    // `http:/host` would otherwise read as a host called `http`.
    if !has_scheme && raw.contains(":/") {
        return None;
    }
    let mut url = if has_scheme {
        Url::parse(raw).ok()?
    } else {
        Url::parse(&format!("http://{raw}")).ok()?
    };
    if !has_scheme && url.port().is_none() {
        // `Url` drops a port that is the scheme's default, so `host:80` looks
        // like a host without a port here.
        let authority = raw.split(['/', '?', '#']).next().unwrap_or(raw);
        if !authority.ends_with(":80") {
            url.set_port(Some(DEFAULT_PORT)).ok()?;
        }
    }
    let host = url.host_str().filter(|host| !host.is_empty())?.to_string();
    let port = url.port_or_known_default()?;
    Some((host, port, url))
}

fn check_dns(ctx: &CheckCtx) -> CheckResult {
    if ctx.remote_checks.is_empty() {
        return CheckResult::Skip("no --remote-check targets".to_string());
    }
    let mut failures: Vec<String> = Vec::new();
    let mut successes: Vec<String> = Vec::new();
    for raw in &ctx.remote_checks {
        // Never `raw` in a message: a target may carry credentials.
        let shown = redact_target_userinfo(raw);
        let Some((host, port, _)) = parse_target(raw) else {
            failures.push(format!("{shown}: unparseable"));
            continue;
        };
        match format!("{host}:{port}").to_socket_addrs() {
            Ok(iter) => {
                let count = iter.count();
                successes.push(format!("{shown}: {count} addr"));
            }
            Err(e) => failures.push(format!("{shown}: {e}")),
        }
    }
    if failures.is_empty() {
        CheckResult::Pass(successes.join("; "))
    } else {
        CheckResult::Fail(
            failures.join("; "),
            Some("verify the host name spelling and DNS resolver".to_string()),
        )
    }
}

fn check_tcp(ctx: &CheckCtx) -> CheckResult {
    if ctx.remote_checks.is_empty() {
        return CheckResult::Skip("no --remote-check targets".to_string());
    }

    let mut results: Vec<String> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    // Per-target attempt bounded to 750 ms — combined with the number of
    // targets this is well inside the 3-second per-check ceiling.
    let per_target = Duration::from_millis(750);

    for raw in &ctx.remote_checks {
        // Never `raw` in a message: a target may carry credentials.
        let shown = redact_target_userinfo(raw);
        let Some((host, port, _)) = parse_target(raw) else {
            failures.push(format!("{shown}: unparseable"));
            continue;
        };
        let addrs = match format!("{host}:{port}").to_socket_addrs() {
            Ok(v) => v.collect::<Vec<_>>(),
            Err(e) => {
                failures.push(format!("{shown}: resolve: {e}"));
                continue;
            }
        };
        let start = Instant::now();
        let mut ok = false;
        for a in addrs.iter() {
            if std::net::TcpStream::connect_timeout(a, per_target).is_ok() {
                ok = true;
                break;
            }
        }
        let elapsed = start.elapsed().as_millis();
        if ok {
            results.push(format!("{shown}: ok in {elapsed} ms"));
        } else {
            failures.push(format!("{shown}: unreachable"));
        }
    }

    if failures.is_empty() {
        CheckResult::Pass(results.join("; "))
    } else if results.is_empty() {
        CheckResult::Fail(
            failures.join("; "),
            Some("check firewall rules and the remote process status".to_string()),
        )
    } else {
        CheckResult::Warn(
            format!(
                "{} ok, {} failed: {}",
                results.len(),
                failures.len(),
                failures.join("; ")
            ),
            Some("check firewall rules for the failing endpoints".to_string()),
        )
    }
}

fn check_http(ctx: &CheckCtx) -> CheckResult {
    if ctx.remote_checks.is_empty() {
        return CheckResult::Skip("no --remote-check targets".to_string());
    }

    // Build a blocking-free request sequence using reqwest's blocking
    // shim through tokio::task::block_in_place isn't possible from a
    // spawn_blocking worker. Use the synchronous `ureq`-like flow via
    // tokio runtime — but since this entire function runs inside
    // spawn_blocking, we use a dedicated one-shot current-thread runtime
    // to drive the async reqwest call with a short deadline.
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            return CheckResult::Warn(format!("failed to spin up sub-runtime: {e}"), None);
        }
    };

    let mut results: Vec<String> = Vec::new();
    let mut failures: Vec<String> = Vec::new();

    for raw in &ctx.remote_checks {
        // Never `raw` in a message: a target may carry credentials.
        let shown = redact_target_userinfo(raw);
        let Some((_, _, mut url)) = parse_target(raw) else {
            failures.push(format!("{shown}: unparseable"));
            continue;
        };
        if url.path() == "/" || url.path().is_empty() {
            url.set_path("/metrics");
        }
        let outcome = rt.block_on(async {
            // Redirects are disabled: the diagnostic should probe the
            // user-supplied URL itself, not whatever it redirects to.
            // This also closes the SSRF foot-gun where a
            // user-supplied URL that resolves to a benign host can
            // redirect the probe towards an internal endpoint (for
            // example, a cloud metadata service on 169.254.169.254).
            // Doctor is opt-in and the user controls the URL list, but
            // a strict `Policy::none()` limits the attack surface when
            // a support bundle is produced from a CI job that accepts
            // user-supplied endpoints.
            let client = reqwest::Client::builder()
                .timeout(Duration::from_millis(1_500))
                .connect_timeout(Duration::from_millis(750))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| e.to_string())?;
            // The error text would repeat the URL, whatever it contains.
            let resp = client
                .get(url)
                .send()
                .await
                .map_err(|e| e.without_url().to_string())?;
            Ok::<u16, String>(resp.status().as_u16())
        });
        match outcome {
            Ok(code) if (200..300).contains(&code) => {
                results.push(format!("{shown}: HTTP {code}"));
            }
            Ok(code) => {
                failures.push(format!("{shown}: HTTP {code}"));
            }
            Err(e) => failures.push(format!("{shown}: {e}")),
        }
    }

    if failures.is_empty() {
        CheckResult::Pass(results.join("; "))
    } else if results.is_empty() {
        CheckResult::Fail(
            failures.join("; "),
            Some("verify all-smi api is running on the remote and /metrics is exposed".to_string()),
        )
    } else {
        CheckResult::Warn(
            format!(
                "{} ok, {} failed: {}",
                results.len(),
                failures.len(),
                failures.join("; ")
            ),
            Some("verify all-smi api is running on the failing remote(s)".to_string()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_parse_with_and_without_a_scheme() {
        for (raw, host, port, url) in [
            ("node", "node", 9090, "http://node:9090/"),
            ("node:9191", "node", 9191, "http://node:9191/"),
            ("node:80", "node", 80, "http://node/"),
            (
                "user:pass@node:9191",
                "node",
                9191,
                "http://user:pass@node:9191/",
            ),
            (
                "user:pass@node",
                "node",
                9090,
                "http://user:pass@node:9090/",
            ),
            (
                "[2001:db8::1]:9191",
                "[2001:db8::1]",
                9191,
                "http://[2001:db8::1]:9191/",
            ),
            ("node:9191/m", "node", 9191, "http://node:9191/m"),
            ("http://node", "node", 80, "http://node/"),
            ("https://node", "node", 443, "https://node/"),
        ] {
            let parsed = parse_target(raw).unwrap_or_else(|| panic!("{raw} parses"));
            assert_eq!(
                (parsed.0.as_str(), parsed.1, parsed.2.as_str()),
                (host, port, url),
                "{raw}"
            );
        }
        for raw in ["", "node:port", "http://", "http:/node"] {
            assert!(parse_target(raw).is_none(), "{raw}");
        }
    }

    /// No check repeats a password, however the target spells it.
    #[test]
    fn messages_never_contain_a_password() {
        let ctx = CheckCtx {
            remote_checks: [
                "http://user:examplepass@127.0.0.1:1",
                "user:examplepass@127.0.0.1:1",
                "http://user:example/pass@127.0.0.1:1",
                "http:/user:examplepass@127.0.0.1:1",
            ]
            .map(String::from)
            .to_vec(),
            ..CheckCtx::default()
        };
        for check in [check_dns, check_tcp, check_http] {
            let text = format!("{:?}", check(&ctx));
            assert!(text.contains("***@127.0.0.1:1"), "{text}");
            assert!(!text.contains("pass"), "{text}");
            assert!(!text.contains("user"), "{text}");
        }
    }
}
