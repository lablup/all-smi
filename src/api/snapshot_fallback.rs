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

//! State behind the `/snapshot` fresh-collect fallback (issue #503).
//!
//! `/snapshot` normally serves the frame the collection loop published.
//! When that frame is missing or stale and no new one arrives within an
//! interval, the handler collects for itself. That path used to build a
//! complete reader set per request, on an async worker (NVML init, CLI
//! probes, a synchronous mount-table listing), and discard the result, so
//! every stale request repeated all of it.
//!
//! This holds what makes the fallback cheap to repeat:
//!
//! * the collector, built once per process on the blocking pool. A build
//!   that hangs is waited for by every request, each for a limited time,
//!   instead of being started again (issue #572),
//! * a [`SectionGate`], so a hung reader holds one blocking thread however
//!   many requests arrive,
//! * the last result, reused while it is younger than the collection
//!   interval and covers the sections a request asks for.
//!
//! It holds the server's [`ProcessPolicy`] too, so a request that lands here
//! gets the process rows a published frame would carry, and none at all when
//! the server does not export processes (issue #566).
//!
//! A fallback snapshot is never published on the bus: it may hold only the
//! sections one client asked for, and it has no sequence number.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};
use tokio::time::Instant;

use crate::api::handlers::snapshot::SectionFilter;
use crate::cli::SnapshotIncludes;
use crate::device::process_list::{ProcessPolicy, apply_process_policy};
use crate::snapshot::{
    DefaultSnapshotCollector, SectionGate, Snapshot, SnapshotCollector, collect_once_gated,
};

/// Builds the fallback collector. Runs on the blocking pool.
pub(crate) type CollectorFactory = Arc<dyn Fn() -> Arc<dyn SnapshotCollector> + Send + Sync>;

/// The one build of the collector, which any number of requests can await.
type CollectorBuild = Shared<BoxFuture<'static, Result<Arc<dyn SnapshotCollector>, String>>>;

/// The last fallback collection.
struct FallbackResult {
    collected_at: Instant,
    filter: SectionFilter,
    snapshot: Arc<Snapshot>,
}

pub(crate) struct SnapshotFallback {
    factory: CollectorFactory,
    process_policy: ProcessPolicy,
    /// The finished or running build. A failed one is removed.
    build: Mutex<Option<CollectorBuild>>,
    gate: SectionGate,
    last: Mutex<Option<FallbackResult>>,
    /// Single-flight lock: at most one fallback collection is in flight.
    lock: tokio::sync::Mutex<()>,
}

impl SnapshotFallback {
    /// A fallback that reads the real device readers.
    pub(crate) fn with_device_readers(process_policy: ProcessPolicy) -> Self {
        Self::new(
            Arc::new(move || {
                Arc::new(DefaultSnapshotCollector::new().with_process_scope(process_policy.scope))
                    as Arc<dyn SnapshotCollector>
            }),
            process_policy,
        )
    }

    pub(crate) fn new(factory: CollectorFactory, process_policy: ProcessPolicy) -> Self {
        Self {
            factory,
            process_policy,
            build: Mutex::new(None),
            gate: SectionGate::new(),
            last: Mutex::new(None),
            lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Acquire the single-flight lock.
    pub(crate) async fn lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.lock.lock().await
    }

    /// The last fallback result, if it is younger than `max_age` and was
    /// collected with every section `filter` asks for.
    pub(crate) fn cached(
        &self,
        filter: &SectionFilter,
        max_age: Duration,
    ) -> Option<Arc<Snapshot>> {
        let last = match self.last.lock() {
            Ok(last) => last,
            Err(poisoned) => poisoned.into_inner(),
        };
        last.as_ref()
            .filter(|result| {
                result.collected_at.elapsed() < max_age && result.filter.covers(filter)
            })
            .map(|result| result.snapshot.clone())
    }

    /// The collector, built on first use on the blocking pool and kept for
    /// the life of the process.
    ///
    /// Waits at most `max_wait`. The build goes on after that, or when the
    /// request is dropped, and later requests wait for the same one. Call this
    /// without holding [`Self::lock`], or queued requests wait in turn.
    pub(crate) async fn collector(
        &self,
        max_wait: Duration,
    ) -> Result<Arc<dyn SnapshotCollector>, String> {
        let build = self
            .lock_build()
            .get_or_insert_with(|| {
                let factory = self.factory.clone();
                let task = tokio::task::spawn_blocking(move || factory());
                let build = async {
                    task.await
                        .map_err(|e| format!("building the snapshot collector failed: {e}"))
                };
                build.boxed().shared()
            })
            .clone();
        let Ok(built) = tokio::time::timeout(max_wait, build.clone()).await else {
            return Err(format!(
                "building the snapshot collector is taking longer than {} ms",
                max_wait.as_millis()
            ));
        };
        if built.is_err() {
            // The next request tries again, unless one already did.
            let mut current = self.lock_build();
            if current.as_ref().is_some_and(|c| c.ptr_eq(&build)) {
                *current = None;
            }
        }
        built
    }

    fn lock_build(&self) -> std::sync::MutexGuard<'_, Option<CollectorBuild>> {
        self.build.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Collect the sections `filter` asks for with the collector from
    /// [`Self::collector`] and remember the result. The caller holds
    /// [`Self::lock`].
    pub(crate) async fn collect(
        &self,
        collector: Arc<dyn SnapshotCollector>,
        filter: &SectionFilter,
        per_reader_timeout: Duration,
    ) -> Arc<Snapshot> {
        // Map the caller-visible `SectionFilter` onto the collector-level
        // `SnapshotIncludes` so the response carries exactly the sections
        // the client asked for, as the cached path does by filtering the
        // always-complete background frame. The server's process setting
        // wins over the client's filter, as it does for a published frame.
        let includes = SnapshotIncludes {
            gpu: filter.gpu,
            cpu: filter.cpu,
            memory: filter.memory,
            chassis: filter.chassis,
            process: filter.process && self.process_policy.enabled,
            storage: filter.storage,
        };
        let mut snapshot =
            collect_once_gated(collector, &includes, per_reader_timeout, &self.gate).await;
        if let Some(rows) = snapshot.processes.as_mut() {
            apply_process_policy(rows, &self.process_policy);
        }
        let snapshot = Arc::new(snapshot);
        let mut last = match self.last.lock() {
            Ok(last) => last,
            Err(poisoned) => poisoned.into_inner(),
        };
        *last = Some(FallbackResult {
            collected_at: Instant::now(),
            filter: *filter,
            snapshot: snapshot.clone(),
        });
        snapshot
    }
}
