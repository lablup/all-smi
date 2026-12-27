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

//! Broadcast bus that fans out one `Snapshot` per collection cycle to every
//! SSE client and the on-demand `/snapshot` handler (issue #193).
//!
//! Design (see the issue's "Broadcast architecture" block):
//!
//! * Exactly one collection task is spawned by `api::server::run_api_mode`.
//!   Each tick produces one `Arc<Snapshot>` and calls
//!   [`FrameBus::publish`], which:
//!   * stores the frame in an internal `RwLock` so `/snapshot` can read it
//!     without blocking the collection loop, and
//!   * forwards the same `Arc`, with its sequence number, through a
//!     [`tokio::sync::broadcast::channel`] so every live SSE subscriber
//!     receives it.
//! * The JSON body of a frame is the same for every client that asks for
//!   the same sections, so [`FrameBus::body_for`] serializes it once per
//!   `(filter, pretty)` and hands every client the same `Arc<str>` (issue
//!   #503).
//! * Each SSE client obtains its own `broadcast::Receiver` through
//!   [`FrameBus::subscribe`]. The channel buffer is intentionally small
//!   (16 frames ≈ 48 s at the default 3 s interval) so a client that
//!   falls behind visibly lags rather than forcing the server to
//!   accumulate unbounded memory — broadcast semantics drop the oldest
//!   frame once the buffer fills.
//! * The collection task never awaits a client. Sending to a
//!   `broadcast::Sender` is non-blocking: it returns `Err(SendError)` only
//!   if there are no receivers, which is the no-client steady state. That
//!   error case is deliberately ignored.
//!
//! The [`FrameBus`] instance is `Clone` (cheap — one `Arc<Inner>`) and is
//! passed to the axum router via `.with_state(...)`. Handlers extract it
//! with `axum::extract::State<FrameBus>`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::sync::{OwnedSemaphorePermit, Semaphore, broadcast};
use tokio::task::JoinError;

use crate::api::handlers::events::configured_max_subscribers;
use crate::api::handlers::snapshot::{SectionFilter, serialize_filtered};
use crate::api::listen::semaphore;
use crate::api::snapshot_fallback::SnapshotFallback;
use crate::device::process_list::ProcessPolicy;
use crate::snapshot::Snapshot;

/// Number of `Arc<Snapshot>` frames buffered in the broadcast channel.
///
/// Capped intentionally small: a client that drops behind by 16 frames is
/// already lagging badly (≥48 s at the default 3 s interval), and the
/// design goal is "no unbounded memory growth" rather than "no dropped
/// frames". Clients see the gap through the synthesised `event: lag`
/// emitted by the SSE handler.
pub const FRAME_BUFFER: usize = 16;

/// How many bodies are serialized at the same time. The blocking pool also
/// runs the device readers, so requests for ever different bodies must not be
/// able to fill it, or to use every core.
const MAX_PARALLEL_BODIES: usize = 4;

/// Broadcast bus handed to the axum router as shared state.
///
/// Cloning a `FrameBus` is cheap — every clone shares the same inner
/// [`broadcast::Sender`] and the same `RwLock<Option<LatestFrame>>`. That
/// means every route handler sees the most recent frame and every new
/// SSE subscriber picks up from the next live publish.
#[derive(Clone)]
pub struct FrameBus {
    inner: Arc<Inner>,
}

struct Inner {
    /// Broadcast channel fanning out every collection cycle. Receivers
    /// are created lazily by [`FrameBus::subscribe`].
    sender: broadcast::Sender<LatestFrame>,
    /// Last published frame (or `None` before the first collection cycle
    /// returns). Stored separately from the broadcast channel so the
    /// `/snapshot` handler can reply without subscribing.
    latest: tokio::sync::RwLock<Option<LatestFrame>>,
    /// Monotonically increasing sequence number stamped onto each frame
    /// before it leaves [`FrameBus::publish`]. Used for SSE `id:` values.
    next_seq: AtomicU64,
    /// Collection interval reported by the caller. The SSE handler clamps
    /// `?throttle=N` against this so clients cannot ask for updates
    /// faster than the server actually produces them.
    collection_interval: Duration,
    /// Serialized bodies of the newest frame, one per `(filter, pretty)`.
    bodies: Mutex<FrameBodyCache>,
    /// [`MAX_PARALLEL_BODIES`] permits.
    body_slots: Arc<Semaphore>,
    #[cfg(test)]
    probe: SerializeProbe,
    /// State of the `/snapshot` fresh-collect fallback: its single-flight
    /// lock, the collector it builds once, and its last result. See
    /// [`SnapshotFallback`].
    fallback: SnapshotFallback,
    /// Cap on concurrent `/events` streams, read once from the environment.
    max_sse_subscribers: usize,
    /// One permit per allowed `/events` stream, or `None` without a cap.
    sse_slots: Option<Arc<Semaphore>>,
}

/// The right to run one `/events` stream. Dropping it frees the slot. Holds
/// nothing when there is no cap.
#[derive(Debug)]
pub struct SseSlot {
    _permit: Option<OwnedSemaphorePermit>,
}

/// Serialized JSON bodies for one frame.
///
/// Keyed by `(filter, pretty)`: the filter is six booleans, so at most 128
/// entries exist, and all of them are dropped when a newer frame arrives.
///
/// Each entry is a per-key cell. The map lock is held only to fetch or
/// insert a cell; the cell admits one serialization at a time, so callers
/// with different keys serialize in parallel while callers with the same
/// key wait for one shared result.
#[derive(Default)]
struct FrameBodyCache {
    seq: u64,
    bodies: BodyCells,
}

type BodyCells = HashMap<(SectionFilter, bool), Arc<BodyCell>>;

/// One cached body. The caller that holds `filling` while `body` is empty
/// fills it.
///
/// A finished body is read without `filling`. That lock is handed from one
/// waiting task to the next, so taking it for every request would make
/// concurrent requests for a finished body run one after the other.
#[derive(Default)]
struct BodyCell {
    body: OnceLock<Arc<str>>,
    filling: Arc<tokio::sync::Mutex<()>>,
}

impl FrameBodyCache {
    /// Start over for frame `seq` unless the cache is at that one or a newer
    /// one. Returns the old cells, to be dropped without the lock: they may
    /// hold many megabytes.
    fn advance_to(&mut self, seq: u64) -> BodyCells {
        if seq <= self.seq {
            return BodyCells::new();
        }
        self.seq = seq;
        std::mem::take(&mut self.bodies)
    }
}

/// Why [`FrameBus::body_for`] has no body.
#[derive(Debug, thiserror::Error)]
pub enum BodyError {
    #[error("{0}")]
    Serialize(#[from] serde_json::Error),
    /// The serializing task panicked, or the runtime is shutting down.
    #[error("serialization task failed: {0}")]
    Join(#[from] JoinError),
}

/// Lets a test count serializations and hold them up.
#[cfg(test)]
#[derive(Default)]
struct SerializeProbe {
    started: std::sync::atomic::AtomicUsize,
    /// A serialization waits while this is locked.
    hold: tokio::sync::Mutex<()>,
}

/// A published frame together with the wall-clock instant at which it was
/// captured. The instant drives the `/snapshot` staleness check; the
/// sequence number keys the per-frame body cache.
#[derive(Clone)]
pub struct LatestFrame {
    pub snapshot: Arc<Snapshot>,
    pub published_at: Instant,
    pub seq: u64,
}

impl FrameBus {
    /// Construct a new bus with the given `collection_interval`. Callers
    /// from the HTTP server pass `Duration::from_secs(interval)` where
    /// `interval` is the merged CLI / config value. `process_policy` must be
    /// the one the collection loop runs with: the `/snapshot` fallback
    /// collects under it when no fresh frame exists.
    pub fn new(collection_interval: Duration, process_policy: ProcessPolicy) -> Self {
        Self::with_fallback(
            collection_interval,
            SnapshotFallback::with_device_readers(process_policy),
            configured_max_subscribers(),
        )
    }

    /// A bus whose `/snapshot` fallback builds its collector with
    /// `factory` instead of the real device readers.
    #[cfg(test)]
    pub(crate) fn with_collector_factory(
        collection_interval: Duration,
        factory: crate::api::snapshot_fallback::CollectorFactory,
        process_policy: ProcessPolicy,
    ) -> Self {
        Self::with_fallback(
            collection_interval,
            SnapshotFallback::new(factory, process_policy),
            configured_max_subscribers(),
        )
    }

    /// A bus that allows `max` concurrent `/events` streams.
    #[cfg(test)]
    pub(crate) fn with_max_sse_subscribers(collection_interval: Duration, max: usize) -> Self {
        Self::with_fallback(
            collection_interval,
            SnapshotFallback::with_device_readers(ProcessPolicy::default()),
            max,
        )
    }

    fn with_fallback(
        collection_interval: Duration,
        fallback: SnapshotFallback,
        max_sse_subscribers: usize,
    ) -> Self {
        let (sender, _rx) = broadcast::channel(FRAME_BUFFER);
        Self {
            inner: Arc::new(Inner {
                sender,
                latest: tokio::sync::RwLock::new(None),
                next_seq: AtomicU64::new(1),
                collection_interval,
                bodies: Mutex::new(FrameBodyCache::default()),
                body_slots: Arc::new(Semaphore::new(MAX_PARALLEL_BODIES)),
                #[cfg(test)]
                probe: SerializeProbe::default(),
                fallback,
                max_sse_subscribers,
                sse_slots: semaphore(max_sse_subscribers),
            }),
        }
    }

    /// Publish one collected snapshot. Stores it as "latest" for the
    /// `/snapshot` handler and fans it out to every SSE subscriber.
    ///
    /// Returns the sequence number stamped on the frame so callers can
    /// emit structured logs correlated with the SSE `id:` field.
    pub async fn publish(&self, snapshot: Snapshot) -> u64 {
        let seq = self.inner.next_seq.fetch_add(1, Ordering::Relaxed);
        let frame = LatestFrame {
            snapshot: Arc::new(snapshot),
            published_at: Instant::now(),
            seq,
        };
        {
            let mut guard = self.inner.latest.write().await;
            *guard = Some(frame.clone());
        }
        // Not left to the next request, which may never come.
        let old_bodies = lock_ignoring_poison(&self.inner.bodies).advance_to(seq);
        drop(old_bodies);
        // A `broadcast::Sender::send` returns `Err` only when every
        // receiver has been dropped. That is the "no clients connected"
        // steady state and is expected, so it must not bubble up.
        let _ = self.inner.sender.send(frame);
        seq
    }

    /// Subscribe a new receiver. Each SSE stream owns exactly one
    /// receiver; when the stream ends the receiver is dropped and the
    /// broadcast channel reclaims its slot. Frames arrive with their
    /// sequence number so the receiver can ask [`Self::body_for`] for the
    /// shared serialized body.
    pub fn subscribe(&self) -> broadcast::Receiver<LatestFrame> {
        self.inner.sender.subscribe()
    }

    /// The JSON body of a published frame for one `(filter, pretty)`.
    ///
    /// Serialized at most once per frame and key: every SSE subscriber and
    /// every `/snapshot` request with the same filter shares one
    /// `Arc<str>`, where each used to convert and serialize the whole
    /// snapshot for itself. The cache holds the newest frame only; a
    /// subscriber that is still working through an older frame gets a
    /// one-off serialization that does not disturb it.
    ///
    /// The global cache lock is held only to fetch or insert the key's
    /// cell, never while serializing or waiting. Concurrent callers for the
    /// same key wait for one result instead of each producing their own,
    /// while callers for other keys are not blocked. After an error the next
    /// caller tries again.
    ///
    /// A client that disconnects drops the future of its request. If that was
    /// still waiting, for another caller or for one of the
    /// [`MAX_PARALLEL_BODIES`] slots, it leaves no work behind and the next
    /// waiter takes its place. A serialization that already runs finishes and
    /// fills the cell for the others.
    pub async fn body_for(
        &self,
        frame: &LatestFrame,
        filter: &SectionFilter,
        pretty: bool,
    ) -> Result<Arc<str>, BodyError> {
        let snapshot = Arc::clone(&frame.snapshot);
        let Some(cell) = self.body_cell(frame.seq, *filter, pretty) else {
            return self.serialize(snapshot, *filter, pretty).await;
        };
        if let Some(body) = cell.body.get() {
            return Ok(Arc::clone(body));
        }
        let filling = Arc::clone(&cell.filling).lock_owned().await;
        if let Some(body) = cell.body.get() {
            return Ok(Arc::clone(body));
        }
        self.serialize_and(snapshot, *filter, pretty, move |body| {
            // Empty until now: only the holder of `filling` sets it.
            let _ = cell.body.set(Arc::clone(body));
            drop(filling);
        })
        .await
    }

    /// [`serialize_filtered`] on the blocking pool, uncached. The JSON of a
    /// large host is megabytes, which would keep an async worker busy.
    pub(crate) async fn serialize(
        &self,
        snapshot: Arc<Snapshot>,
        filter: SectionFilter,
        pretty: bool,
    ) -> Result<Arc<str>, BodyError> {
        self.serialize_and(snapshot, filter, pretty, |_| ()).await
    }

    /// [`Self::serialize`], and hand the body to `store` on the blocking pool,
    /// which happens even when the caller has gone away by then.
    async fn serialize_and(
        &self,
        snapshot: Arc<Snapshot>,
        filter: SectionFilter,
        pretty: bool,
        store: impl FnOnce(&Arc<str>) + Send + 'static,
    ) -> Result<Arc<str>, BodyError> {
        // The semaphore is never closed, so this cannot fail.
        let slot = Arc::clone(&self.inner.body_slots).acquire_owned().await;
        #[cfg(test)]
        let inner = Arc::clone(&self.inner);
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            #[cfg(test)]
            {
                inner.probe.started.fetch_add(1, Ordering::SeqCst);
                drop(inner.probe.hold.blocking_lock());
            }
            // The conversion copies the text, so it belongs in here as well.
            let body = Arc::from(serialize_filtered(&snapshot, &filter, pretty)?);
            store(&body);
            Ok(body)
        })
        .await?
    }

    /// The cache cell of one key, or `None` when frame `seq` is older than the
    /// cached one: it is not cached and never will be.
    fn body_cell(&self, seq: u64, filter: SectionFilter, pretty: bool) -> Option<Arc<BodyCell>> {
        let mut cache = lock_ignoring_poison(&self.inner.bodies);
        if seq < cache.seq {
            return None;
        }
        // Only for a request that comes between the two steps of `publish`.
        cache.advance_to(seq);
        Some(Arc::clone(
            cache.bodies.entry((filter, pretty)).or_default(),
        ))
    }

    /// State of the `/snapshot` fresh-collect fallback.
    pub(crate) fn fallback(&self) -> &SnapshotFallback {
        &self.inner.fallback
    }

    /// Reserve one of the `/events` streams. `Err` holds the cap, when all of
    /// them are taken. Unlike [`Self::subscriber_count`], this does not count
    /// `/snapshot` requests that wait for a frame, and two requests cannot
    /// get the same slot (issue #563).
    pub fn try_sse_slot(&self) -> Result<SseSlot, usize> {
        let permit = match &self.inner.sse_slots {
            Some(slots) => Some(
                slots
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| self.inner.max_sse_subscribers)?,
            ),
            None => None,
        };
        Ok(SseSlot { _permit: permit })
    }

    /// Current number of receivers: the `/events` streams and the
    /// `/snapshot` requests that wait for a frame. Used by the test suite to
    /// verify that dropped connections release theirs, and for the
    /// operator-facing log line.
    pub fn subscriber_count(&self) -> usize {
        self.inner.sender.receiver_count()
    }

    /// Read the most recent published frame without blocking the
    /// collection loop. `None` before the first cycle completes.
    pub async fn latest(&self) -> Option<LatestFrame> {
        self.inner.latest.read().await.clone()
    }

    /// Collection interval used to clamp `?throttle=N` and to compute the
    /// `/snapshot` staleness threshold.
    pub fn collection_interval(&self) -> Duration {
        self.inner.collection_interval
    }

    /// Acquire the single-flight lock for a `/snapshot` fresh collect.
    ///
    /// Without this, a burst of `/snapshot` requests against a
    /// freshly-started server (no cached frame yet) or a stalled collector
    /// (cached frame older than `2 * interval`) would each run their own
    /// hardware read and saturate the Tokio blocking pool in parallel.
    ///
    /// Returns a guard; while held, any other task attempting to acquire
    /// the same guard will wait. Callers should acquire, re-read
    /// [`Self::latest`] and the fallback's last result (either may have
    /// been refreshed while waiting), and only collect if both are still
    /// stale. See `api::handlers::snapshot::resolve_snapshot` for the
    /// usage pattern.
    pub async fn lock_fresh_collect(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.inner.fallback.lock().await
    }

    /// The next sequence number that would be assigned. Exposed so tests
    /// and handlers can reason about the channel state; publishers must
    /// continue to use [`Self::publish`].
    #[cfg(test)]
    pub fn next_seq(&self) -> u64 {
        self.inner.next_seq.load(Ordering::Relaxed)
    }
}

/// Lock a plain-data mutex; a panic while it was held cannot leave it in a
/// state worth refusing to read.
fn lock_ignoring_poison<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

#[cfg(test)]
#[path = "frame_bus_tests.rs"]
mod tests;
