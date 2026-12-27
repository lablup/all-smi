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

//! Server-Sent Events `/events` handler (issue #193).
//!
//! Subscribes each client to the shared [`FrameBus`] and streams one SSE
//! frame per collection cycle. Lagging subscribers are surfaced as
//! synthetic `event: lag` frames so the client learns about dropped
//! frames instead of silently missing them.

use std::convert::Infallible;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::IntoResponse;
use axum::response::Response;
use axum::response::sse::{Event, KeepAlive, Sse};
use futures_util::Stream;
use futures_util::stream::unfold;
use serde::Deserialize;
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::error::RecvError;

use crate::api::frame_bus::{FrameBus, LatestFrame, SseSlot};
use crate::api::listen::limit_from_env;

use super::snapshot::{SectionFilter, parse_include};

/// Default keep-alive interval. Matches the `HTTP2_KEEPALIVE_SECS` figure
/// referenced in the issue body; reverse proxies typically idle-timeout
/// a connection between 60 s (nginx default) and 75 s (haproxy default),
/// so 30 s sits comfortably under both.
pub const DEFAULT_HEARTBEAT_SECS: u64 = 30;

/// Upper bound for `?heartbeat=`. Writing to a client is how the server finds
/// out that it is gone, so a long interval would keep its slot and its
/// connection in use for as long (issue #563).
pub const MAX_HEARTBEAT_SECS: u64 = 60;

/// Upper bound for `?throttle=` so a buggy client cannot silently request a
/// gap without end. 24 h feels like a generous ceiling.
pub const MAX_INTERVAL_SECS: u64 = 86_400;

/// Default cap on the number of concurrent SSE subscribers. 256 fits the
/// expected operator profile (≤ 10 dashboards + a handful of
/// CLI `curl -N` tails + headroom). Clients beyond the cap are rejected
/// with `503 Service Unavailable` so a misbehaving caller (leaked
/// `EventSource` in a hot-reload loop, deliberate `while true; do curl`)
/// cannot exhaust file descriptors, broadcast-channel slots, or
/// per-connection tokio tasks.
///
/// Operators who legitimately fan out to more subscribers can raise the
/// cap via `ALL_SMI_API_MAX_SSE_SUBSCRIBERS`.
pub const DEFAULT_MAX_SSE_SUBSCRIBERS: usize = 256;

/// Read the SSE subscriber cap from the environment, falling back to
/// [`DEFAULT_MAX_SSE_SUBSCRIBERS`]. A parse failure logs a warning and
/// keeps the default so misconfiguration never disables the cap
/// silently; setting the value to `0` explicitly disables the cap.
pub(crate) fn configured_max_subscribers() -> usize {
    limit_from_env(
        "ALL_SMI_API_MAX_SSE_SUBSCRIBERS",
        DEFAULT_MAX_SSE_SUBSCRIBERS,
    )
}

/// Shortest time between two warnings about rejected subscriptions.
const REJECTION_LOG_INTERVAL_SECS: u64 = 60;

/// Limits the warning about rejected subscriptions. A client that keeps
/// reconnecting would otherwise add a line for every attempt (issue #578).
struct RejectionLog {
    /// Time of the last warning plus one, or 0 before the first.
    last: AtomicU64,
    suppressed: AtomicU64,
}

static REJECTION_LOG: RejectionLog = RejectionLog::new();

impl RejectionLog {
    const fn new() -> Self {
        Self {
            last: AtomicU64::new(0),
            suppressed: AtomicU64::new(0),
        }
    }

    /// Whether to log a rejection at `now_secs`: `Some` with the number of
    /// rejections left out since the last line, or `None` to leave this one
    /// out as well.
    fn should_log_rejection(&self, now_secs: u64) -> Option<u64> {
        let last = self.last.load(Ordering::Relaxed);
        let now = now_secs.saturating_add(1);
        let is_due = last == 0 || now.abs_diff(last) >= REJECTION_LOG_INTERVAL_SECS;
        // Of several threads that find it due, one wins the exchange.
        if is_due
            && self
                .last
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            return Some(self.suppressed.swap(0, Ordering::Relaxed));
        }
        self.suppressed.fetch_add(1, Ordering::Relaxed);
        None
    }
}

/// Seconds on a clock that never goes backwards.
fn monotonic_secs() -> u64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().as_secs()
}

#[derive(Debug, Default, Deserialize)]
pub struct EventsQuery {
    /// Comma-separated section filter, same grammar as the `/snapshot`
    /// `?include=` param.
    pub include: Option<String>,
    /// Minimum interval between emitted snapshot frames, in seconds.
    /// Clamped to `>= collection_interval` so clients cannot ask for
    /// updates faster than the server actually produces them.
    pub throttle: Option<u64>,
    /// Keep-alive interval in seconds. Falls back to
    /// [`DEFAULT_HEARTBEAT_SECS`] when omitted or when a value of `0` is
    /// supplied, and is at most [`MAX_HEARTBEAT_SECS`].
    pub heartbeat: Option<u64>,
}

/// SSE entry point. Per the issue spec, a `Last-Event-ID` header hint is
/// acknowledged but ignored — `all-smi` does not retain history, so the
/// client resumes with the next live frame regardless of the ID it sends.
pub async fn events_handler(
    State(bus): State<FrameBus>,
    Query(params): Query<EventsQuery>,
    headers: HeaderMap,
) -> Response {
    let filter = parse_include(params.include.as_deref());
    let throttle = resolve_throttle(params.throttle, bus.collection_interval());
    let heartbeat = resolve_heartbeat(params.heartbeat);

    // Cap concurrent SSE subscribers to protect the server from FD /
    // memory exhaustion via a misbehaving or malicious client. The slot
    // moves into the stream below and is free again when that is dropped.
    let slot = match bus.try_sse_slot() {
        Ok(slot) => slot,
        Err(cap) => {
            if let Some(suppressed) = REJECTION_LOG.should_log_rejection(monotonic_secs()) {
                tracing::warn!(
                    current_subscribers = bus.subscriber_count(),
                    cap,
                    suppressed,
                    "rejecting SSE subscriptions: subscriber cap reached. Raise \
                     ALL_SMI_API_MAX_SSE_SUBSCRIBERS, or set it to 0 to disable the cap. Repeated at \
                     most once a minute; `suppressed` counts the rejections since the last line."
                );
            }
            let body = serde_json::json!({
                "error": "subscriber_cap_exceeded",
                "message": format!(
                    "SSE subscriber cap {cap} reached; retry later or tune \
                     ALL_SMI_API_MAX_SSE_SUBSCRIBERS"
                ),
            })
            .to_string();
            let mut resp = (StatusCode::SERVICE_UNAVAILABLE, body).into_response();
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            resp.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            // `Retry-After` helps well-behaved clients (including browsers
            // following the `EventSource` reconnection algorithm) back off
            // instead of spamming the server while we are already at capacity.
            resp.headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
            return resp;
        }
    };

    // `Last-Event-ID` is logged but never used for replay. Including it in
    // the debug trace helps operators match up a reconnect with the
    // preceding disconnect when chasing flaky-network bugs. Truncate the
    // logged value so an attacker cannot inflate log lines with a
    // giant header.
    if let Some(id) = headers.get("last-event-id").and_then(|v| v.to_str().ok()) {
        const MAX_LOGGED_ID: usize = 256;
        let mut boundary = id.len().min(MAX_LOGGED_ID);
        while boundary > 0 && !id.is_char_boundary(boundary) {
            boundary -= 1;
        }
        tracing::debug!(
            client_last_event_id = %&id[..boundary],
            truncated = id.len() > boundary,
            "SSE client reconnected; history replay not supported, resuming with next live frame"
        );
    }

    let stream = build_sse_stream(bus.clone(), bus.subscribe(), slot, filter, throttle);
    let sse = Sse::new(stream).keep_alive(KeepAlive::new().interval(heartbeat).text("keep-alive"));

    // Discourage reverse proxies (nginx, cloudfront, etc.) from
    // accumulating the event stream into a single buffered chunk. The
    // response body stays the axum-rendered SSE body; we only layer on
    // extra headers before returning.
    let mut extra = HeaderMap::new();
    extra.insert("X-Accel-Buffering", HeaderValue::from_static("no"));
    extra.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    (extra, sse).into_response()
}

fn resolve_throttle(user: Option<u64>, collection_interval: Duration) -> Duration {
    let floor = collection_interval.as_secs();
    // `u64::clamp(lo, hi)` panics when `lo > hi`. A misconfigured
    // `--interval` above `MAX_INTERVAL_SECS` (24 h) would otherwise
    // panic every events handler invocation. Saturate the floor at
    // `MAX_INTERVAL_SECS` so the invariant holds without disrupting
    // the normal "floor == collection interval" behaviour.
    let effective_floor = floor.min(MAX_INTERVAL_SECS);
    let secs = user.unwrap_or(0).clamp(effective_floor, MAX_INTERVAL_SECS);
    // When the user either omitted `throttle` or asked for `0`, the
    // `.clamp(collection_interval, ...)` above already yields the
    // collection interval — keeping the SSE cadence aligned with the
    // producer by default.
    if secs == 0 {
        collection_interval
    } else {
        Duration::from_secs(secs)
    }
}

fn resolve_heartbeat(user: Option<u64>) -> Duration {
    let secs = user.unwrap_or(0);
    if secs == 0 {
        Duration::from_secs(DEFAULT_HEARTBEAT_SECS)
    } else {
        Duration::from_secs(secs.clamp(1, MAX_HEARTBEAT_SECS))
    }
}

/// Per-stream state carried through `futures_util::stream::unfold`.
struct StreamState {
    bus: FrameBus,
    rx: Receiver<LatestFrame>,
    /// Held until the client is gone.
    _slot: SseSlot,
    filter: SectionFilter,
    throttle: Duration,
    last_emit: Option<Instant>,
}

/// Build the per-client event stream. Isolated from the handler so the
/// test module can drive it with a synthetic channel.
///
/// `bus` is the bus `rx` was subscribed on; the stream asks it for each
/// frame's serialized body, which is shared by every client with the same
/// filter (issue #503). `slot` is released when the stream is dropped.
pub fn build_sse_stream(
    bus: FrameBus,
    rx: Receiver<LatestFrame>,
    slot: SseSlot,
    filter: SectionFilter,
    throttle: Duration,
) -> impl Stream<Item = Result<Event, Infallible>> {
    unfold(
        StreamState {
            bus,
            rx,
            _slot: slot,
            filter,
            throttle,
            last_emit: None,
        },
        |mut state| async move {
            loop {
                match state.rx.recv().await {
                    Ok(frame) => {
                        // Enforce the `?throttle=` minimum interval
                        // between snapshot frames. Dropped frames from
                        // throttling are simply not reported — `lag`
                        // events are reserved for broadcast-buffer drops,
                        // which indicate server backpressure rather than
                        // an intentional rate limit.
                        if let Some(prev) = state.last_emit
                            && prev.elapsed() < state.throttle
                        {
                            continue;
                        }
                        let event = build_snapshot_event(&state.bus, &frame, &state.filter).await;
                        state.last_emit = Some(Instant::now());
                        return Some((Ok(event), state));
                    }
                    Err(RecvError::Lagged(n)) => {
                        // After a lag event the receiver has been
                        // advanced to the head of the channel; the next
                        // `recv()` will return the freshest frame so the
                        // client immediately recovers.
                        let event = build_lag_event(n);
                        return Some((Ok(event), state));
                    }
                    Err(RecvError::Closed) => {
                        // The sender was dropped, which only happens
                        // during server shutdown. Cleanly terminate the
                        // stream.
                        return None;
                    }
                }
            }
        },
    )
}

async fn build_snapshot_event(
    bus: &FrameBus,
    frame: &LatestFrame,
    filter: &SectionFilter,
) -> Event {
    // Compact JSON holds no raw newline or carriage return (both are
    // escaped inside strings), so it is a valid single-line `data:` field,
    // byte for byte what `json_data` wrote here before.
    match bus.body_for(frame, filter, false).await {
        Ok(body) => Event::default()
            .event("snapshot")
            .id(event_id_for(frame))
            .data(&*body),
        Err(err) => error_event(&err.to_string()),
    }
}

fn build_lag_event(dropped: u64) -> Event {
    let payload = serde_json::json!({ "dropped": dropped });
    Event::default()
        .event("lag")
        .json_data(&payload)
        .unwrap_or_else(|e| error_event(&e.to_string()))
}

fn error_event(message: &str) -> Event {
    let payload = serde_json::json!({ "error": message });
    Event::default()
        .event("error")
        .json_data(&payload)
        // Falling back to a literal comment when even the error event
        // fails to serialize avoids an infinite retry loop.
        .unwrap_or_else(|_| Event::default().comment("serialization failure"))
}

/// Synthesise a stable `id:` value for an emitted snapshot event.
///
/// Clients can use the `id` to detect missing frames. The `Snapshot`
/// struct's `timestamp` field gives a human-readable id that maps 1:1 to
/// the frame's `timestamp` field in the body — enough for reconnect
/// diagnostics even though the server intentionally ignores the
/// `Last-Event-ID` header on resume.
fn event_id_for(frame: &LatestFrame) -> String {
    frame.snapshot.timestamp.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::frame_bus::FrameBus;
    use crate::device::process_list::ProcessPolicy;
    use crate::snapshot::Snapshot;
    use futures_util::StreamExt;

    fn minimal_snapshot() -> Snapshot {
        Snapshot {
            schema: 1,
            timestamp: "2026-04-20T00:00:01Z".to_string(),
            hostname: "h".to_string(),
            gpus: Some(Vec::new()),
            cpus: Some(Vec::new()),
            memory: Some(Vec::new()),
            chassis: Some(Vec::new()),
            processes: None,
            storage: None,
            errors: Vec::new(),
        }
    }

    #[test]
    fn resolve_throttle_clamps_below_collection_interval() {
        let d = resolve_throttle(Some(1), Duration::from_secs(5));
        assert_eq!(d, Duration::from_secs(5));
    }

    #[test]
    fn resolve_throttle_defaults_to_collection_interval() {
        let d = resolve_throttle(None, Duration::from_secs(3));
        assert_eq!(d, Duration::from_secs(3));
    }

    #[test]
    fn resolve_heartbeat_defaults_to_thirty() {
        let d = resolve_heartbeat(None);
        assert_eq!(d, Duration::from_secs(DEFAULT_HEARTBEAT_SECS));
    }

    #[test]
    fn resolve_heartbeat_accepts_custom_value() {
        let d = resolve_heartbeat(Some(10));
        assert_eq!(d, Duration::from_secs(10));
    }

    #[test]
    fn a_heartbeat_is_at_most_a_minute() {
        for (asked, expected) in [(59, 59), (60, 60), (61, 60), (MAX_INTERVAL_SECS, 60)] {
            assert_eq!(
                resolve_heartbeat(Some(asked)),
                Duration::from_secs(expected)
            );
        }
    }

    /// Regression for the security review of #193: `u64::clamp(lo, hi)`
    /// panics when `lo > hi`. A misconfigured collection interval above
    /// `MAX_INTERVAL_SECS` used to crash every `/events` handler call;
    /// the handler must now cap the floor instead of panicking.
    #[test]
    fn resolve_throttle_does_not_panic_when_collection_interval_exceeds_max() {
        let huge = Duration::from_secs(MAX_INTERVAL_SECS + 3600);
        let d = resolve_throttle(Some(60), huge);
        // When the floor would otherwise exceed the ceiling, the helper
        // saturates at `MAX_INTERVAL_SECS`. The concrete value is a
        // secondary concern — not panicking is the hard requirement.
        assert!(d <= Duration::from_secs(MAX_INTERVAL_SECS));
    }

    /// Same regression without a user value: even the default path must
    /// survive a misconfigured interval without panicking.
    #[test]
    fn resolve_throttle_handles_none_with_oversize_interval() {
        let huge = Duration::from_secs(MAX_INTERVAL_SECS * 2);
        let d = resolve_throttle(None, huge);
        // The caller asked to align with the collection cadence; we
        // simply must not panic. Returning the saturated ceiling is the
        // documented degraded behaviour.
        assert!(d <= Duration::from_secs(MAX_INTERVAL_SECS));
    }

    #[test]
    fn rejections_are_logged_once_a_minute_with_a_count() {
        let log = RejectionLog::new();
        assert_eq!(log.should_log_rejection(0), Some(0));
        assert_eq!(log.should_log_rejection(0), None);
        assert_eq!(log.should_log_rejection(59), None);
        assert_eq!(log.should_log_rejection(60), Some(2));
        assert_eq!(log.should_log_rejection(119), None);
        assert_eq!(log.should_log_rejection(500), Some(1));
        assert_eq!(log.should_log_rejection(560), Some(0));
    }

    /// A thread can arrive with a slightly older time than the one that
    /// logged last. A much older one means that the clock was set back.
    #[test]
    fn an_older_time_neither_repeats_the_line_nor_silences_it() {
        let log = RejectionLog::new();
        assert_eq!(log.should_log_rejection(1000), Some(0));
        assert_eq!(log.should_log_rejection(999), None);
        assert_eq!(log.should_log_rejection(10), Some(1));
        assert_eq!(log.should_log_rejection(70), Some(0));
    }

    #[test]
    fn concurrent_rejections_log_one_line() {
        let log = RejectionLog::new();
        let logged = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        (0..100)
                            .filter(|_| log.should_log_rejection(5).is_some())
                            .count()
                    })
                })
                .collect();
            threads
                .into_iter()
                .map(|t| t.join().unwrap())
                .sum::<usize>()
        });
        assert_eq!(logged, 1);
        assert_eq!(log.should_log_rejection(65), Some(799));
    }

    #[tokio::test]
    async fn stream_emits_published_frame() {
        let bus = FrameBus::new(Duration::from_millis(10), ProcessPolicy::default());
        let filter = SectionFilter::default_http();
        let rx = bus.subscribe();
        bus.publish(minimal_snapshot()).await;
        let stream = build_sse_stream(
            bus.clone(),
            rx,
            bus.try_sse_slot().unwrap(),
            filter,
            Duration::from_millis(10),
        );
        futures_util::pin_mut!(stream);
        let next = stream.next().await.expect("stream yields at least once");
        assert!(next.is_ok());
    }

    #[tokio::test]
    async fn lag_event_emitted_when_receiver_falls_behind() {
        let bus = FrameBus::new(Duration::from_millis(10), ProcessPolicy::default());
        let filter = SectionFilter::default_http();
        let rx = bus.subscribe();
        // Fill the broadcast buffer past `FRAME_BUFFER` so the next
        // `recv()` sees a `Lagged` error.
        for _ in 0..(crate::api::frame_bus::FRAME_BUFFER + 4) {
            bus.publish(minimal_snapshot()).await;
        }
        let stream = build_sse_stream(
            bus.clone(),
            rx,
            bus.try_sse_slot().unwrap(),
            filter,
            Duration::from_millis(10),
        );
        futures_util::pin_mut!(stream);
        let first = stream.next().await.expect("stream yields at least once");
        assert!(first.is_ok());
    }

    /// Call the handler as the router does, and return the response with its
    /// stream still open.
    async fn subscribe(bus: &FrameBus) -> Response {
        events_handler(
            State(bus.clone()),
            Query(EventsQuery::default()),
            HeaderMap::new(),
        )
        .await
    }

    /// Issue #563: the check and the subscription used to be two steps, so
    /// simultaneous requests could pass the check together, and `/snapshot`
    /// requests that wait for a frame took slots away.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn simultaneous_requests_get_exactly_the_configured_streams() {
        const CAP: usize = 8;
        const REQUESTS: usize = 64;
        let bus = FrameBus::with_max_sse_subscribers(Duration::from_secs(1), CAP);
        let _snapshot_waiters: Vec<_> = (0..CAP).map(|_| bus.subscribe()).collect();
        let start = std::sync::Arc::new(tokio::sync::Barrier::new(REQUESTS));
        let requests: Vec<_> = (0..REQUESTS)
            .map(|_| {
                let (bus, start) = (bus.clone(), start.clone());
                tokio::spawn(async move {
                    start.wait().await;
                    subscribe(&bus).await
                })
            })
            .collect();
        let (mut open, mut refused) = (Vec::new(), Vec::new());
        for request in requests {
            let response = request.await.unwrap();
            match response.status() {
                StatusCode::OK => open.push(response),
                _ => refused.push(response),
            }
        }
        assert_eq!((open.len(), refused.len()), (CAP, REQUESTS - CAP));
        for response in &refused {
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(response.headers()[header::RETRY_AFTER], "5");
        }

        // A client that leaves makes room for the next one.
        drop(open.pop());
        let next = subscribe(&bus).await;
        assert_eq!(next.status(), StatusCode::OK);
        assert_eq!(
            subscribe(&bus).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn a_cap_of_zero_means_no_cap() {
        let bus = FrameBus::with_max_sse_subscribers(Duration::from_secs(1), 0);
        let mut open = Vec::new();
        for _ in 0..DEFAULT_MAX_SSE_SUBSCRIBERS + 1 {
            open.push(subscribe(&bus).await);
        }
        assert!(open.iter().all(|r| r.status() == StatusCode::OK));
    }
}
