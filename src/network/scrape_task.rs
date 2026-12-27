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

//! One host's scrape: fetch with bounded retries, then parse inside the
//! host's own task so the collector loop only merges results (issue #500).

use std::sync::Arc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use tokio::sync::Semaphore;

use crate::common::config::{AppConfig, EnvConfig};
use crate::network::metrics_parser::{MAX_METRICS_TEXT_BYTES, MetricsParser, ParsedRemoteMetrics};

use super::client::read_response_text_with_limit;

/// Bodies up to this size are parsed inline on the host task; larger ones
/// move to the blocking pool so a big exposition cannot stall a runtime
/// worker. Below the threshold the pool hop costs more than the parse.
pub(crate) const INLINE_PARSE_MAX_BYTES: usize = 64 * 1024;

/// What one host task hands back to the collector loop.
pub(crate) enum ScrapeOutcome {
    /// The host answered and its body parsed.
    Parsed(Box<ParsedRemoteMetrics>),
    /// The host answered with an empty body.
    Empty,
    /// The scrape failed; the message's prefix selects the status chip.
    Failed(String),
}

/// Everything a host task needs, cloned out of the `NetworkClient`.
pub(crate) struct ScrapeJob {
    pub(crate) client: reqwest::Client,
    pub(crate) auth_token: Option<String>,
    pub(crate) semaphore: Arc<Semaphore>,
    /// When the job got its permit and turned to its host.
    pub(crate) started: Arc<OnceLock<Instant>>,
    pub(crate) host: String,
    pub(crate) host_id: String,
    pub(crate) stagger: Duration,
    pub(crate) request_timeout: Duration,
}

impl ScrapeJob {
    pub(crate) async fn run(self) -> ScrapeOutcome {
        // Stagger connection attempts to avoid overwhelming the listen queue
        tokio::time::sleep(self.stagger).await;

        // Acquire semaphore permit to limit concurrency
        let Ok(_permit) = self.semaphore.acquire().await else {
            return ScrapeOutcome::Failed("Connection limiter closed".to_string());
        };

        let _ = self.started.set(Instant::now());

        let url = match super::NetworkClient::validate_and_build_url(&self.host) {
            Ok(url) => url,
            Err(e) => return ScrapeOutcome::Failed(format!("Invalid URL: {e}")),
        };

        let text = match self.fetch_body(&url).await {
            Ok(text) => text,
            Err(message) => return ScrapeOutcome::Failed(message),
        };
        if text.is_empty() {
            return ScrapeOutcome::Empty;
        }
        match parse_body(text, self.host_id).await {
            Ok(parsed) => ScrapeOutcome::Parsed(Box::new(parsed)),
            Err(message) => ScrapeOutcome::Failed(message),
        }
    }

    fn timeout_message(&self, error: &reqwest::Error) -> String {
        format!(
            "timeout: no response within {} ms ({error})",
            self.request_timeout.as_millis()
        )
    }

    fn request(&self, url: &str) -> reqwest::RequestBuilder {
        let request = self.client.get(url);
        match &self.auth_token {
            // Marks the header as sensitive, which hides it from `Debug`.
            Some(token) => request.bearer_auth(token),
            None => request,
        }
    }

    /// Fetch the metrics body. Fast failures (connection refused, HTTP 5xx)
    /// are retried up to `AppConfig::RETRY_ATTEMPTS` times; a timeout is not,
    /// because another attempt against a host that does not answer would
    /// only run into the tick deadline.
    async fn fetch_body(&self, url: &str) -> Result<String, String> {
        let attempts = AppConfig::RETRY_ATTEMPTS.max(1);
        for attempt in 1..=attempts {
            let last = attempt == attempts;
            // Bind the send result to a local variable to ensure
            // temporaries are dropped before surrounding locals (Rust 2024 drop order).
            let send_result = self.request(url).send().await;
            match send_result {
                Ok(response) if response.status().is_success() => {
                    match read_response_text_with_limit(response, MAX_METRICS_TEXT_BYTES).await {
                        Ok(text) => return Ok(text),
                        Err(e) if e.is_timeout() => return Err(self.timeout_message(&e)),
                        Err(e) if last => return Err(format!("Text parse error: {e}")),
                        Err(_) => {}
                    }
                }
                Ok(response) => {
                    let status = response.status();
                    if status.is_redirection() {
                        return Err(format!(
                            "HTTP {}: redirects are not followed; configure the final URL",
                            status.as_u16()
                        ));
                    }
                    if last || !status.is_server_error() {
                        return Err(format!("HTTP {status}"));
                    }
                }
                Err(e) if e.is_timeout() => return Err(self.timeout_message(&e)),
                Err(e) if last => {
                    return Err(format!("Connection error after {attempt} attempts: {e}"));
                }
                Err(_) => {}
            }

            tokio::time::sleep(Duration::from_millis(EnvConfig::retry_delay(attempt))).await;
        }
        Err("All retry attempts failed".to_string())
    }
}

/// Parse one host's body, on the blocking pool when it is large.
///
/// If the tick deadline aborts the host task while a blocking parse runs,
/// the parse finishes in the background and its result is dropped; the
/// work is bounded by the 10 MiB body cap.
async fn parse_body(text: String, host_id: String) -> Result<ParsedRemoteMetrics, String> {
    if text.len() <= INLINE_PARSE_MAX_BYTES {
        return Ok(MetricsParser::new().parse_metrics_with_chassis(&text, &host_id));
    }
    tokio::task::spawn_blocking(move || {
        MetricsParser::new().parse_metrics_with_chassis(&text, &host_id)
    })
    .await
    .map_err(|e| format!("Metrics parse failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_token_is_not_part_of_a_request_debug_print() {
        let job = ScrapeJob {
            client: reqwest::Client::new(),
            auth_token: Some("test-token".to_string()),
            semaphore: Arc::new(Semaphore::new(1)),
            started: Arc::default(),
            host: "localhost:9090".to_string(),
            host_id: "localhost:9090".to_string(),
            stagger: Duration::ZERO,
            request_timeout: Duration::from_secs(1),
        };
        let request = job
            .request("http://localhost:9090/metrics")
            .build()
            .unwrap();
        let printed = format!("{request:?}");
        assert!(printed.contains("authorization"), "{printed}");
        assert!(!printed.contains("test-token"), "{printed}");
    }
}
