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

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::{Arc, Mutex, Once, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use futures_util::stream::{FuturesUnordered, StreamExt};
use hyper_util::client::proxy::matcher::Matcher as ProxyMatcher;
use regex::Regex;
use url::Host;

use crate::app_state::ConnectionStatus;
use crate::common::config::{AppConfig, EnvConfig};
use crate::common::http_hosts::{parse_http_host_url, token_transport_is_safe};
use crate::device::{ChassisInfo, CpuInfo, GpuInfo, MemoryInfo};
use crate::network::metrics_parser::{ParsedProcessRow, ParsedRemoteMetrics};

use super::host_backoff::{BackoffTable, ScrapeTimeouts, backing_off_message};
use super::scrape_task::{ScrapeJob, ScrapeOutcome};
use crate::storage::info::StorageInfo;

const INITIAL_METRICS_BODY_CAPACITY: usize = 64 * 1024;

/// Whether the bearer token goes to non-loopback `http://` hosts when
/// [`ALLOW_INSECURE_AUTH_ENV`] is not set.
const ALLOW_INSECURE_AUTH_BY_DEFAULT: bool = false;
const ALLOW_INSECURE_AUTH_ENV: &str = "ALL_SMI_ALLOW_INSECURE_AUTH";

/// Status of a host the token must not be sent to. The `insecure-auth`
/// prefix is what `ConnectionStatus::mark_failure` classifies on.
const INSECURE_AUTH_MESSAGE: &str = "insecure-auth: token not sent over cleartext HTTP; \
     use https:// or set ALL_SMI_ALLOW_INSECURE_AUTH=1";

/// Read the value of [`ALLOW_INSECURE_AUTH_ENV`].
fn insecure_auth_allowed(value: Option<&str>) -> bool {
    match value.map(str::trim) {
        None | Some("") => ALLOW_INSECURE_AUTH_BY_DEFAULT,
        Some(value) => value == "1" || value.eq_ignore_ascii_case("true"),
    }
}

/// Whether sending the token to `host` would expose it on the network. An
/// endpoint that does not parse is never contacted, so it exposes nothing.
fn is_cleartext_target(host: &str) -> bool {
    parse_http_host_url(host).is_ok_and(|url| !token_transport_is_safe(&url))
}

pub(crate) async fn read_response_text_with_limit(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<String, reqwest::Error> {
    // Do not trust Content-Length enough to preallocate the full advertised
    // size. A small hint avoids repeated growth for normal responses without
    // letting a malicious header reserve the entire limit before any bytes
    // arrive.
    let initial_capacity = response
        .content_length()
        .and_then(|length| usize::try_from(length).ok())
        .unwrap_or_default()
        .min(max_bytes)
        .min(INITIAL_METRICS_BODY_CAPACITY);
    let mut body = Vec::with_capacity(initial_capacity);

    while body.len() < max_bytes {
        let Some(chunk) = response.chunk().await? else {
            break;
        };
        let bytes_to_copy = chunk.len().min(max_bytes - body.len());
        body.extend_from_slice(&chunk[..bytes_to_copy]);

        if bytes_to_copy < chunk.len() || body.len() == max_bytes {
            break;
        }
    }

    // Dropping a response whose body exceeded the limit cancels the remaining
    // body stream instead of buffering it in the background. Match reqwest's
    // `Response::text` behavior for malformed UTF-8 by replacing invalid byte
    // sequences rather than rejecting the entire scrape.
    drop(response);
    Ok(String::from_utf8(body)
        .unwrap_or_else(|invalid| String::from_utf8_lossy(invalid.as_bytes()).into_owned()))
}

/// Collect task results until every handle has been awaited or `budget`
/// elapses. When the budget elapses once, every remaining handle is aborted
/// and collection continues: a task that finished before the abort still
/// delivers its result, and a cancelled one is skipped. Every handle has been
/// awaited before this returns, so no aborted task can overlap with a later
/// collector tick. Returns whether the deadline fired.
async fn collect_until_deadline<T>(
    tasks: &mut FuturesUnordered<tokio::task::JoinHandle<T>>,
    budget: Duration,
    mut on_result: impl FnMut(T),
) -> bool {
    let mut deadline_hit = false;
    let timeout_future = tokio::time::sleep(budget);
    tokio::pin!(timeout_future);

    while !tasks.is_empty() {
        tokio::select! {
            biased;
            _ = &mut timeout_future, if !deadline_hit => {
                deadline_hit = true;
                for task in tasks.iter() {
                    task.abort();
                }
            }
            Some(task_result) = tasks.next() => {
                // An Err is a task cancelled by the abort above (or a
                // panic): no result to merge.
                if let Ok(value) = task_result {
                    on_result(value);
                }
            }
        }
    }
    deadline_hit
}

pub struct NetworkClient {
    client: reqwest::Client,
    auth_token: Option<String>,
    /// Send the token to non-loopback `http://` hosts too.
    allow_insecure_auth: bool,
    proxy: Option<ProxyMatcher>,
    note_local_addresses: bool,
    #[cfg(test)]
    pub(crate) keep_idle: bool,
    timeouts: ScrapeTimeouts,
    /// Per-host failure history. Kept here rather than in `AppState` so
    /// `record --source=remote`, which has no `AppState`, backs off too.
    failures: Mutex<FailureHistory>,
}

#[derive(Default)]
struct FailureHistory {
    backoff: BackoffTable,
    /// Last error of each failing host, shown while the host backs off.
    last_errors: HashMap<String, String>,
    /// First host that got no turn on the last tick. The next one starts
    /// with it, so that slow hosts cannot keep the same hosts waiting.
    next_first: Option<String>,
}

/// Whether `proxy` reads requests to `host`, a loopback `http://` target.
fn is_proxied_loopback(proxy: &ProxyMatcher, host: &str) -> bool {
    parse_http_host_url(host).is_ok_and(|url| {
        url.scheme() == "http"
            && token_transport_is_safe(&url)
            && url
                .as_str()
                .parse::<axum::http::Uri>()
                .is_ok_and(|uri| proxy.intercept(&uri).is_some())
    })
}

/// Whether `host` is a loopback, private, or link-local address.
fn is_local_address(host: &str) -> bool {
    let Ok(url) = parse_http_host_url(host) else {
        return false;
    };
    let ip = match url.host() {
        Some(Host::Domain(name)) => return name == "localhost",
        Some(Host::Ipv4(ip)) => IpAddr::V4(ip),
        Some(Host::Ipv6(ip)) => IpAddr::V6(ip),
        None => return false,
    };
    match ip {
        IpAddr::V4(ip) => ip.is_private() || ip.is_loopback() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unspecified(),
    }
}

/// Settings of a [`NetworkClient`].
pub(crate) struct ClientOptions {
    pub(crate) auth_token: Option<String>,
    pub(crate) allow_insecure_auth: bool,
    pub(crate) timeouts: ScrapeTimeouts,
    /// Keep one idle connection per host between refreshes.
    pub(crate) keep_idle: bool,
    /// The proxies requests go through, for the notice about the token. The
    /// client itself reads the same settings when it is built.
    pub(crate) proxy: Option<ProxyMatcher>,
    /// Mention loopback and private addresses among the startup notices.
    pub(crate) note_local_addresses: bool,
}

impl Default for ClientOptions {
    /// No token, and nothing read from the environment.
    fn default() -> Self {
        Self {
            auth_token: None,
            allow_insecure_auth: ALLOW_INSECURE_AUTH_BY_DEFAULT,
            timeouts: ScrapeTimeouts::default(),
            keep_idle: true,
            proxy: None,
            note_local_addresses: false,
        }
    }
}

impl ClientOptions {
    /// Default settings plus the token settings from the environment.
    pub(crate) fn from_env() -> Self {
        let auth_token = std::env::var("ALL_SMI_AUTH_TOKEN")
            .ok()
            .filter(|token| !token.trim().is_empty());
        if auth_token.is_some() {
            eprintln!("Using authentication token from ALL_SMI_AUTH_TOKEN environment variable");
        }
        let allow = std::env::var(ALLOW_INSECURE_AUTH_ENV).ok();
        Self {
            auth_token,
            allow_insecure_auth: insecure_auth_allowed(allow.as_deref()),
            proxy: Some(ProxyMatcher::from_system()),
            note_local_addresses: std::env::var("SUPPRESS_LOCALHOST_WARNING").is_err(),
            ..Self::default()
        }
    }
}

/// Internal structured result used by the remote view collector. The public
/// [`NetworkClient::fetch_remote_data`] tuple remains unchanged for embedding
/// callers while the in-crate pipeline can carry chassis records as well.
#[derive(Default)]
pub(crate) struct RemoteScrapeData {
    pub(crate) gpu_info: Vec<GpuInfo>,
    pub(crate) cpu_info: Vec<CpuInfo>,
    pub(crate) memory_info: Vec<MemoryInfo>,
    pub(crate) storage_info: Vec<StorageInfo>,
    pub(crate) chassis_info: Vec<ChassisInfo>,
    pub(crate) vgpu_info: Vec<crate::device::VgpuHostInfo>,
    pub(crate) mig_info: Vec<crate::device::MigGpuInfo>,
    pub(crate) process_info: Vec<ParsedProcessRow>,
    pub(crate) connection_statuses: Vec<ConnectionStatus>,
}

impl NetworkClient {
    /// Client with the token settings from `ALL_SMI_AUTH_TOKEN` and
    /// `ALL_SMI_ALLOW_INSECURE_AUTH`, which are read here once.
    pub fn new() -> Self {
        Self::with_options(ClientOptions::from_env())
    }

    /// Client with explicit scrape time bounds, for tests that cannot wait
    /// out the production budget.
    #[cfg(test)]
    pub(crate) fn with_timeouts(timeouts: ScrapeTimeouts) -> Self {
        Self::with_options(ClientOptions {
            timeouts,
            ..ClientOptions::default()
        })
    }

    pub(crate) fn with_options(options: ClientOptions) -> Self {
        let ClientOptions {
            auth_token,
            allow_insecure_auth,
            timeouts,
            keep_idle,
            proxy,
            note_local_addresses,
        } = options;
        let max_idle_per_host = if keep_idle {
            AppConfig::POOL_MAX_IDLE_PER_HOST
        } else {
            0
        };

        let client = reqwest::Client::builder()
            .connect_timeout(timeouts.connect)
            .timeout(timeouts.request)
            // Explicitly disable redirects: the operator configures the exact
            // endpoint, and a monitored host must not be able to make the
            // viewer send requests to other addresses (SSRF).
            .redirect(reqwest::redirect::Policy::none())
            .pool_idle_timeout(Duration::from_secs(AppConfig::POOL_IDLE_TIMEOUT_SECS))
            .pool_max_idle_per_host(max_idle_per_host)
            .tcp_keepalive(Duration::from_secs(AppConfig::TCP_KEEPALIVE_SECS))
            .http2_keep_alive_interval(Duration::from_secs(AppConfig::HTTP2_KEEPALIVE_SECS))
            .build()
            .unwrap();

        Self {
            client,
            auth_token,
            allow_insecure_auth,
            proxy,
            note_local_addresses,
            #[cfg(test)]
            keep_idle,
            timeouts,
            failures: Mutex::default(),
        }
    }

    /// Number of `hosts` that sending the token to would expose it. 0 without
    /// a token.
    fn cleartext_token_targets(&self, hosts: &[String]) -> usize {
        if self.auth_token.is_none() {
            return 0;
        }
        hosts.iter().filter(|h| is_cleartext_target(h)).count()
    }

    /// Number of `hosts` that are never contacted because the token would
    /// cross the network in cleartext.
    pub(crate) fn refused_hosts(&self, hosts: &[String]) -> usize {
        if self.allow_insecure_auth {
            return 0;
        }
        self.cleartext_token_targets(hosts)
    }

    /// What the operator should know before the first scrape of `hosts`.
    pub(crate) fn startup_notices(&self, hosts: &[String]) -> Vec<String> {
        let mut notices: Vec<String> = self
            .token_notice(hosts)
            .into_iter()
            .chain(self.proxy_notice(hosts))
            .collect();
        if self.note_local_addresses && hosts.iter().any(|h| is_local_address(h)) {
            notices.push(
                "some hosts have loopback, private, or link-local addresses \
                 (set SUPPRESS_LOCALHOST_WARNING=1 to hide this)"
                    .to_string(),
            );
        }
        notices
    }

    /// A proxy setting also covers loopback, where the token is sent over
    /// plain HTTP because it should not leave the machine.
    fn proxy_notice(&self, hosts: &[String]) -> Option<String> {
        let proxy = self.proxy.as_ref().filter(|_| self.auth_token.is_some())?;
        let proxied = hosts
            .iter()
            .filter(|h| is_proxied_loopback(proxy, h))
            .count();
        (proxied > 0).then(|| {
            format!(
                "requests to {proxied} of {} hosts are loopback, but go through the configured \
                 HTTP proxy, which can read the token. Add these hosts to NO_PROXY",
                hosts.len()
            )
        })
    }

    /// What the operator should know about the token before the first scrape.
    pub(crate) fn token_notice(&self, hosts: &[String]) -> Option<String> {
        let exposed = self.cleartext_token_targets(hosts);
        if exposed == 0 {
            return None;
        }
        Some(if self.allow_insecure_auth {
            format!(
                "{ALLOW_INSECURE_AUTH_ENV} is set: the token is sent over cleartext HTTP to \
                 {exposed} of {} hosts",
                hosts.len()
            )
        } else {
            format!(
                "{exposed} of {} hosts will not be contacted, because the token would be sent \
                 over cleartext HTTP. Use https:// or set {ALLOW_INSECURE_AUTH_ENV}=1",
                hosts.len()
            )
        })
    }

    /// Validate and build a secure URL from the host string
    pub(crate) fn validate_and_build_url(host: &str) -> Result<String, String> {
        // Use the same syntax contract as startup validation so collector
        // retries cannot reinterpret an endpoint that was accepted earlier.
        let mut url = crate::common::http_hosts::parse_http_host_url(host)
            .map_err(|error| error.to_string())?;

        // Set the path to /metrics
        url.set_path("/metrics");

        // Clear any query parameters and fragments to prevent injection
        url.set_query(None);
        url.set_fragment(None);

        Ok(url.to_string())
    }

    /// Scrape every host once.
    ///
    /// `re` is unused since issue #500 (the parser no longer runs a regex)
    /// and is kept only for source compatibility.
    // The library's only entry point to the scrape pipeline; the binary
    // calls `fetch_remote_metrics` directly.
    #[allow(clippy::type_complexity)]
    pub async fn fetch_remote_data(
        &self,
        hosts: &[String],
        semaphore: &Arc<tokio::sync::Semaphore>,
        re: &Regex,
    ) -> (
        Vec<GpuInfo>,
        Vec<CpuInfo>,
        Vec<MemoryInfo>,
        Vec<StorageInfo>,
        Vec<crate::device::VgpuHostInfo>,
        Vec<crate::device::MigGpuInfo>,
        Vec<ParsedProcessRow>,
        Vec<ConnectionStatus>,
    ) {
        let _ = re;
        let data = self.fetch_remote_metrics(hosts, semaphore).await;
        (
            data.gpu_info,
            data.cpu_info,
            data.memory_info,
            data.storage_info,
            data.vgpu_info,
            data.mig_info,
            data.process_info,
            data.connection_statuses,
        )
    }

    fn lock_failures(&self) -> std::sync::MutexGuard<'_, FailureHistory> {
        self.failures.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Scrape every host once within `ScrapeTimeouts::budget`.
    ///
    /// Hosts in backoff are not contacted and report a `backing-off`
    /// status, and with a token, hosts it must not be sent to report
    /// `insecure-auth`. Hosts still pending at the deadline report `timeout`.
    /// Every configured host therefore gets exactly one status per call, in
    /// the order of `hosts`.
    pub(crate) async fn fetch_remote_metrics(
        &self,
        hosts: &[String],
        semaphore: &Arc<tokio::sync::Semaphore>,
    ) -> RemoteScrapeData {
        let mut data = RemoteScrapeData::default();
        let host_ids: Vec<String> = hosts
            .iter()
            .map(|host| crate::common::http_hosts::http_host_identifier(host))
            .collect();
        let mut statuses: Vec<Option<ConnectionStatus>> = vec![None; hosts.len()];

        // Pick the hosts to contact this tick and drop backoff entries for
        // hosts that left the configuration.
        let mut to_scrape: Vec<usize> = Vec::with_capacity(hosts.len());
        let mut cleartext_targets = 0_usize;
        {
            let now = Instant::now();
            let mut history = self.lock_failures();
            let configured: HashSet<&str> = host_ids.iter().map(String::as_str).collect();
            history.backoff.retain_configured(&configured);
            history
                .last_errors
                .retain(|host_id, _| configured.contains(host_id.as_str()));
            for (index, host_id) in host_ids.iter().enumerate() {
                if self.auth_token.is_some() && is_cleartext_target(&hosts[index]) {
                    if !self.allow_insecure_auth {
                        // Not a failed attempt, so it stays out of the
                        // backoff table.
                        let mut status =
                            ConnectionStatus::new(host_id.clone(), hosts[index].clone());
                        status.mark_failure(INSECURE_AUTH_MESSAGE.to_string());
                        statuses[index] = Some(status);
                        continue;
                    }
                    cleartext_targets += 1;
                }
                match history.backoff.pending_backoff(host_id, now) {
                    Some((remaining, failures)) => {
                        let mut status =
                            ConnectionStatus::new(host_id.clone(), hosts[index].clone());
                        let mut message = backing_off_message(remaining, failures);
                        if let Some(error) = history.last_errors.get(host_id) {
                            message = format!("{message}; last error: {error}");
                        }
                        status.mark_failure(message);
                        status.consecutive_failures = failures;
                        statuses[index] = Some(status);
                    }
                    None => to_scrape.push(index),
                }
            }
            if let Some(first) = history.next_first.take()
                && let Some(position) = to_scrape.iter().position(|&i| host_ids[i] == first)
            {
                to_scrape.rotate_left(position);
            }
        }

        if cleartext_targets > 0 {
            static CLEARTEXT_TOKEN_WARNING: Once = Once::new();
            CLEARTEXT_TOKEN_WARNING.call_once(|| {
                tracing::warn!(
                    hosts = cleartext_targets,
                    "sending the authentication token over cleartext HTTP"
                );
            });
        }

        // Parallel data collection with concurrency limiting and retries
        let mut fetch_futures = FuturesUnordered::new();
        let spawn_count = to_scrape.len();
        let started: Vec<Arc<OnceLock<Instant>>> = hosts.iter().map(|_| Arc::default()).collect();
        for (spawn_index, &index) in to_scrape.iter().enumerate() {
            let job = ScrapeJob {
                client: self.client.clone(),
                auth_token: self.auth_token.clone(),
                semaphore: semaphore.clone(),
                started: started[index].clone(),
                host: hosts[index].clone(),
                host_id: host_ids[index].clone(),
                stagger: Duration::from_millis(EnvConfig::connection_stagger_delay(
                    spawn_index,
                    spawn_count,
                )),
                request_timeout: self.timeouts.request,
            };
            fetch_futures.push(tokio::spawn(async move { (index, job.run().await) }));
        }

        let mut pending: HashSet<usize> = to_scrape.iter().copied().collect();
        let deadline_hit = collect_until_deadline(
            &mut fetch_futures,
            self.timeouts.budget,
            |(index, outcome)| {
                pending.remove(&index);
                let mut status =
                    ConnectionStatus::new(host_ids[index].clone(), hosts[index].clone());
                match outcome {
                    ScrapeOutcome::Failed(message) => status.mark_failure(message),
                    ScrapeOutcome::Empty => status.mark_success(),
                    ScrapeOutcome::Parsed(parsed) => {
                        status.mark_success();
                        status.actual_hostname = instance_name(&parsed);
                        data.merge(*parsed);
                    }
                }
                statuses[index] = Some(status);
            },
        )
        .await;

        // A host that waited for a connection slot until the deadline, or got
        // one too late to even connect, has not failed.
        let ended = Instant::now();
        let queued: HashSet<usize> = pending
            .iter()
            .copied()
            .filter(|&index| {
                deadline_hit
                    && started[index]
                        .get()
                        .is_none_or(|start| ended.duration_since(*start) < self.timeouts.connect)
            })
            .collect();
        for &index in &pending {
            let budget_ms = self.timeouts.budget.as_millis();
            let mut status = ConnectionStatus::new(host_ids[index].clone(), hosts[index].clone());
            status.mark_failure(if started[index].get().is_none() && deadline_hit {
                format!("timeout: not attempted within {budget_ms} ms (queued)")
            } else if queued.contains(&index) {
                format!("timeout: started too late within {budget_ms} ms (queued)")
            } else if deadline_hit {
                format!("timeout: no response within {budget_ms} ms")
            } else {
                "Scrape task failed".to_string()
            });
            statuses[index] = Some(status);
        }

        // Feed this tick's results into the backoff table. Hosts skipped
        // while backing off, or queued, keep their schedule untouched.
        {
            let now = Instant::now();
            let mut history = self.lock_failures();
            history.next_first = to_scrape
                .iter()
                .find(|i| queued.contains(i))
                .map(|&i| host_ids[i].clone());
            for &index in to_scrape.iter().filter(|i| !queued.contains(i)) {
                let Some(status) = statuses[index].as_mut() else {
                    continue;
                };
                let host_id = &host_ids[index];
                if status.is_connected {
                    history.backoff.record_success(host_id);
                    history.last_errors.remove(host_id);
                } else {
                    status.consecutive_failures = history.backoff.record_failure(host_id, now);
                    if let Some(error) = &status.last_error {
                        history.last_errors.insert(host_id.clone(), error.clone());
                    }
                }
            }
        }

        data.connection_statuses = statuses.into_iter().flatten().collect();
        data
    }

    #[cfg(test)]
    pub(crate) fn backoff_entry(&self, host_id: &str) -> Option<super::host_backoff::HostBackoff> {
        self.lock_failures().backoff.get(host_id).copied()
    }

    /// Make every backed-off host eligible again, as if its window passed.
    #[cfg(test)]
    pub(crate) fn expire_backoff_for_tests(&self) {
        self.lock_failures().backoff.expire_all();
    }

    #[cfg(test)]
    pub(crate) fn record_failure_for_tests(&self, host_id: &str) {
        self.lock_failures()
            .backoff
            .record_failure(host_id, Instant::now());
    }
}

/// Display name for a host: the `instance` label of its first device row.
fn instance_name(parsed: &ParsedRemoteMetrics) -> Option<String> {
    let metrics = &parsed.metrics;
    metrics
        .gpu_info
        .first()
        .map(|gpu| gpu.instance.clone())
        .or_else(|| metrics.cpu_info.first().map(|cpu| cpu.instance.clone()))
        .or_else(|| metrics.memory_info.first().map(|mem| mem.instance.clone()))
        .or_else(|| {
            parsed
                .chassis_info
                .first()
                .map(|chassis| chassis.instance.clone())
        })
}

impl RemoteScrapeData {
    fn merge(&mut self, parsed: ParsedRemoteMetrics) {
        self.gpu_info.extend(parsed.metrics.gpu_info);
        self.cpu_info.extend(parsed.metrics.cpu_info);
        self.memory_info.extend(parsed.metrics.memory_info);
        self.storage_info.extend(parsed.metrics.storage_info);
        self.chassis_info.extend(parsed.chassis_info);
        self.vgpu_info.extend(parsed.metrics.vgpu_info);
        self.mig_info.extend(parsed.metrics.mig_info);
        self.process_info.extend(parsed.metrics.process_info);
    }
}

impl Default for NetworkClient {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[path = "client_scrape_tests.rs"]
mod scrape_tests;

#[cfg(test)]
mod tests {
    use std::future::pending;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[tokio::test]
    async fn response_body_reading_stops_at_byte_limit() {
        const BODY_SIZE: usize = 128 * 1024;
        const READ_LIMIT: usize = 1024;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 1024];
            let _ = socket.read(&mut request).await;
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {BODY_SIZE}\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n"
            );
            socket.write_all(headers.as_bytes()).await.unwrap();
            let _ = socket.write_all(&vec![b'x'; BODY_SIZE]).await;
        });

        let response = reqwest::Client::new()
            .get(format!("http://{address}/metrics"))
            .send()
            .await
            .unwrap();
        let text = read_response_text_with_limit(response, READ_LIMIT)
            .await
            .unwrap();

        assert_eq!(text.len(), READ_LIMIT);
        assert!(text.bytes().all(|byte| byte == b'x'));
        let _ = server.await;
    }

    #[test]
    fn cleartext_token_opt_out_needs_an_explicit_yes() {
        for (value, allowed) in [
            (None, false),
            (Some(""), false),
            (Some("0"), false),
            (Some("false"), false),
            (Some("yes"), false),
            (Some("1"), true),
            (Some("true"), true),
            (Some(" TRUE "), true),
        ] {
            assert_eq!(insecure_auth_allowed(value), allowed, "{value:?}");
        }
    }

    #[tokio::test]
    async fn collect_until_deadline_waits_for_cancellation() {
        struct DropCounter(Arc<AtomicUsize>);

        impl Drop for DropCounter {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let dropped = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let task_dropped = dropped.clone();
        let task = tokio::spawn(async move {
            let _counter = DropCounter(task_dropped);
            let _ = started_tx.send(());
            pending::<()>().await;
        });
        started_rx.await.unwrap();

        let mut tasks = FuturesUnordered::new();
        tasks.push(task);
        let mut results = 0;
        let hit =
            collect_until_deadline(&mut tasks, Duration::from_millis(10), |_| results += 1).await;

        assert!(hit);
        assert_eq!(results, 0);
        assert!(tasks.is_empty());
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn collect_until_deadline_keeps_results_finished_before_abort() {
        let mut tasks = FuturesUnordered::new();
        tasks.push(tokio::spawn(async { 1_u32 }));
        tasks.push(tokio::spawn(async {
            pending::<()>().await;
            2_u32
        }));
        // Let the first task finish; its handle is complete but not yet
        // polled by the collector when the zero budget fires.
        tokio::task::yield_now().await;

        let mut results = Vec::new();
        let hit = collect_until_deadline(&mut tasks, Duration::ZERO, |v| results.push(v)).await;

        assert!(hit);
        assert_eq!(results, vec![1]);
        assert!(tasks.is_empty());
    }

    #[tokio::test]
    async fn collect_until_deadline_without_timeout_returns_all_results() {
        let mut tasks = FuturesUnordered::new();
        for value in 0..3_u32 {
            tasks.push(tokio::spawn(async move { value }));
        }
        let mut results = Vec::new();
        let hit =
            collect_until_deadline(&mut tasks, Duration::from_secs(30), |v| results.push(v)).await;
        results.sort_unstable();
        assert!(!hit);
        assert_eq!(results, vec![0, 1, 2]);
    }
}
