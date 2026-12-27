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

//! Background collection loop for `all-smi api` mode.
//!
//! Extracted from `server.rs` so the server module stays focused on
//! listener setup and so the loop can grow SSE-producer responsibilities
//! (issue #193) without blowing the 500-line soft limit.
//!
//! Division of labour (issue #503): every reader call is blocking (driver
//! ioctls, sysfs, CLI fallbacks, the disk capacity refresh), so the whole
//! read phase of a tick runs in one `spawn_blocking` task and never on an
//! async worker. The async side only takes the `AppState` write lock,
//! integrates energy, renders the `/metrics` body once, and publishes the
//! frame.

use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use tokio::time::MissedTickBehavior;

use crate::api::FrameBus;
use crate::api::handlers::SharedState;
use crate::api::handlers::ready::is_ready;
use crate::api::metrics::render::{MetricsRenderInputs, render_prometheus_exposition};
use crate::app_state::AppState;
use crate::device::process_list::{
    ProcessPolicy, apply_process_policy, collect_process_rows_scoped,
};
use crate::device::readers::common_cache::RetryGate;
use crate::device::{
    ChassisInfo, ChassisReader, CpuInfo, CpuReader, GpuInfo, GpuReader, MemoryInfo, MemoryReader,
    ProcessInfo, create_chassis_reader, get_cpu_readers, get_gpu_readers, get_memory_readers,
};
use crate::snapshot::{SNAPSHOT_SCHEMA_VERSION, Snapshot};
use crate::storage::disk_cache::DiskCache;
use crate::storage::info::StorageInfo;
use crate::utils::get_hostname;

/// Everything one tick reads from the host.
pub(crate) struct Collected {
    pub gpus: Vec<GpuInfo>,
    pub cpus: Vec<CpuInfo>,
    pub memory: Vec<MemoryInfo>,
    pub processes: Vec<ProcessInfo>,
    pub chassis: Vec<ChassisInfo>,
    pub storage: Vec<StorageInfo>,
}

/// A GPU reader left out at startup because its driver was not ready.
pub(crate) struct LateGpuReader {
    /// Builds the reader if the device answers now. Blocking.
    probe: Box<dyn Fn() -> Option<Box<dyn GpuReader>> + Send + Sync>,
    gate: RetryGate,
    attached: OnceLock<()>,
}

impl LateGpuReader {
    const INITIAL_BACKOFF: Duration = Duration::from_secs(60);
    const MAX_BACKOFF: Duration = Duration::from_secs(900);

    /// `now` is when the device was last found absent; the first probe is
    /// [`Self::INITIAL_BACKOFF`] later.
    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    fn new(
        now: Instant,
        probe: impl Fn() -> Option<Box<dyn GpuReader>> + Send + Sync + 'static,
    ) -> Self {
        let gate = RetryGate::new();
        gate.fail(now, Self::INITIAL_BACKOFF);
        Self {
            probe: Box::new(probe),
            gate,
            attached: OnceLock::new(),
        }
    }

    /// The reader, once, on the first probe that finds the device.
    fn take(&self, now: Instant) -> Option<Box<dyn GpuReader>> {
        if self.attached.get().is_some() {
            return None;
        }
        let reader = self
            .gate
            .run(now, Self::INITIAL_BACKOFF, Self::MAX_BACKOFF, &self.probe)?;
        self.attached.set(()).is_ok().then_some(reader)
    }
}

/// The long-lived reader set the loop collects from.
///
/// Shared with the blocking pool through an `Arc`, so construction and
/// every per-tick read happen off the async workers. `DiskCache` needs
/// `&mut self`, hence the mutex; only one tick runs at a time, so it is
/// never contended.
pub(crate) struct CollectionReaders {
    /// Grows when `late_gpu_reader` finds its device. The lock is held only
    /// to copy or extend the list, never while a reader or a probe runs.
    gpu_readers: RwLock<Vec<Arc<dyn GpuReader>>>,
    /// Windows only, and only when no NVIDIA GPU answered at startup: there
    /// detection depends on the driver being ready.
    late_gpu_reader: Option<LateGpuReader>,
    cpu_readers: Vec<Box<dyn CpuReader>>,
    memory_readers: Vec<Box<dyn MemoryReader>>,
    chassis_reader: Box<dyn ChassisReader>,
    disks: Mutex<DiskCache>,
    hostname: String,
    process_policy: ProcessPolicy,
}

impl CollectionReaders {
    /// Build every reader. Blocking: NVML init, CLI probes, and the first
    /// mount-table listing all happen here.
    pub(crate) fn new(process_policy: ProcessPolicy) -> Self {
        // CPU readers first: the macOS reader takes its first utilization
        // sample at construction and its first tick waits only for what is
        // left of the warm-up interval, so building the other readers after
        // it overlaps that wait (issue #414).
        let cpu_readers = get_cpu_readers();
        let gpu_readers = get_gpu_readers().into_iter().map(Arc::from).collect();
        #[cfg(target_os = "windows")]
        let late_gpu_reader = {
            use crate::device::reader_factory::{late_nvidia_reader, nvidia_reader_may_appear};
            nvidia_reader_may_appear()
                .then(|| LateGpuReader::new(Instant::now(), late_nvidia_reader))
        };
        #[cfg(not(target_os = "windows"))]
        let late_gpu_reader = None;
        let memory_readers = get_memory_readers();
        let chassis_reader = create_chassis_reader();
        Self {
            gpu_readers: RwLock::new(gpu_readers),
            late_gpu_reader,
            cpu_readers,
            memory_readers,
            chassis_reader,
            // Shared with the view collector and `LocalStorageReader`: the
            // mount table is enumerated off the loop every 30 s, and each
            // cycle only refreshes capacities.
            disks: Mutex::new(DiskCache::new()),
            hostname: get_hostname(),
            process_policy,
        }
    }

    /// The process list for this tick.
    ///
    /// Deliberately the single place the loop assembles processes, so a
    /// different process source can replace this one call.
    fn collect_processes(&self, gpu_readers: &[Arc<dyn GpuReader>]) -> Vec<ProcessInfo> {
        let mut rows = collect_process_rows_scoped(gpu_readers, self.process_policy.scope);
        apply_process_policy(&mut rows, &self.process_policy);
        rows
    }

    /// The GPU readers for a tick at `now`, with a late one added if its
    /// device has appeared.
    fn gpu_readers_at(&self, now: Instant) -> Vec<Arc<dyn GpuReader>> {
        let late = self.late_gpu_reader.as_ref().and_then(|l| l.take(now));
        if let Some(reader) = late {
            tracing::info!("collection loop: a GPU became available after startup");
            self.gpu_readers
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .push(Arc::from(reader));
        }
        self.gpu_readers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Run the whole read phase of one tick. Blocking.
    pub(crate) fn collect(&self) -> Collected {
        let gpu_readers = self.gpu_readers_at(Instant::now());
        let gpus: Vec<GpuInfo> = gpu_readers
            .iter()
            .flat_map(|reader| reader.get_gpu_info())
            .collect();

        let cpus: Vec<CpuInfo> = self
            .cpu_readers
            .iter()
            .flat_map(|reader| reader.get_cpu_info())
            .collect();

        let memory: Vec<MemoryInfo> = self
            .memory_readers
            .iter()
            .flat_map(|reader| reader.get_memory_info())
            .collect();

        let processes = if self.process_policy.enabled {
            self.collect_processes(&gpu_readers)
        } else {
            Vec::new()
        };

        // Collect chassis-level info (DMI, thermals, power).
        let chassis: Vec<ChassisInfo> = self
            .chassis_reader
            .get_chassis_info()
            .into_iter()
            .map(|mut ci| {
                // Aggregate GPU power into chassis total if not already set.
                let total_gpu_power = crate::metrics::gpu_readings::total_power_watts(&gpus);
                crate::metrics::gpu_readings::fill_chassis_power(&mut ci, total_gpu_power);
                ci
            })
            .collect();

        let storage = match self.disks.lock() {
            Ok(mut disks) => disks.storage_info(&self.hostname),
            // A reader panic on an earlier tick poisoned the cache. Its
            // state is a plain mount list, so keep using it.
            Err(poisoned) => poisoned.into_inner().storage_info(&self.hostname),
        };

        Collected {
            gpus,
            cpus,
            memory,
            processes,
            chassis,
            storage,
        }
    }
}

/// Run the collection loop forever. Caller spawns this as a tokio task.
///
/// Each tick:
///
/// 1. Reads every device type on the blocking pool.
/// 2. Integrates power samples into the energy accountant so Prometheus
///    counters remain monotonic.
/// 3. Renders the `/metrics` exposition once and stores it in `AppState`,
///    so a scrape is a pointer clone (issue #503).
/// 4. Moves the collected vectors into a [`Snapshot`] and publishes it
///    through the [`FrameBus`] so `/events` and `/snapshot` both see the
///    same frame.
///
/// Step 4 deliberately does *not* gate sections on `processes`: the SSE
/// handler applies a per-client `?include=` filter at emit time, so every
/// published frame must carry every section the server is configured to
/// collect. `processes` remains opt-in at the server level because it is
/// expensive to enumerate on hosts with thousands of GPU-using
/// processes.
pub async fn run_collection_loop(
    state: SharedState,
    bus: FrameBus,
    interval_secs: u64,
    process_policy: ProcessPolicy,
) {
    let readers =
        match tokio::task::spawn_blocking(move || CollectionReaders::new(process_policy)).await {
            Ok(readers) => Arc::new(readers),
            Err(e) => {
                tracing::error!("collection loop: building the device readers failed: {e}");
                return;
            }
        };
    let hostname = readers.hostname.clone();
    run_loop_with(
        state,
        bus,
        Duration::from_secs(interval_secs),
        hostname,
        process_policy.enabled,
        move || readers.collect(),
    )
    .await;
}

/// The loop itself, with the read phase injected so tests can drive it
/// with a fake reader set.
///
/// Ticks come from a [`tokio::time::interval`], so tick start times are
/// `interval` apart regardless of how long a collection takes (the old
/// trailing sleep made the period `interval + collection time`). With
/// [`MissedTickBehavior::Delay`], a collection that overruns the interval
/// makes the ticks run back to back instead of bursting to catch up. The
/// first tick fires immediately.
pub(crate) async fn run_loop_with<F>(
    state: SharedState,
    bus: FrameBus,
    interval: Duration,
    hostname: String,
    processes_enabled: bool,
    collect: F,
) where
    F: Fn() -> Collected + Send + Sync + 'static,
{
    let collect = Arc::new(collect);
    // `tokio::time::interval` panics on a zero period.
    let mut ticker = tokio::time::interval(interval.max(Duration::from_millis(1)));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        ticker.tick().await;

        let collect = collect.clone();
        let collected = match tokio::task::spawn_blocking(move || collect()).await {
            Ok(collected) => collected,
            Err(e) => {
                // A reader panicked (or the runtime is shutting down).
                // Skip this tick; the previous `/metrics` body and frame
                // stay in place and the next tick tries again.
                tracing::warn!("collection loop: skipping a tick, the read phase failed: {e}");
                continue;
            }
        };

        publish_tick(&state, &bus, &hostname, processes_enabled, collected).await;
    }
}

/// The async half of a tick: account energy, render `/metrics`, publish.
pub(crate) async fn publish_tick(
    state: &SharedState,
    bus: &FrameBus,
    hostname: &str,
    processes_enabled: bool,
    collected: Collected,
) {
    let Collected {
        gpus,
        cpus,
        memory,
        processes,
        chassis,
        storage,
    } = collected;

    // Render while holding the write lock, after the energy integration,
    // so the stored body is consistent with the counters it prints. The
    // device vectors are read from the locals: `/metrics` no longer reads
    // them out of `AppState`, so nothing here needs a clone.
    {
        let mut guard = state.write().await;
        if guard.loading {
            guard.loading = false;
        }
        integrate_power_samples(&mut guard, &gpus, &cpus, &chassis);
        let body = render_prometheus_exposition(&MetricsRenderInputs {
            gpu_info: &gpus,
            process_info: &processes,
            cpu_info: &cpus,
            memory_info: &memory,
            storage_info: &storage,
            runtime_environment: &guard.runtime_environment,
            chassis_info: &chassis,
            vgpu_info: &guard.vgpu_info,
            mig_info: &guard.mig_info,
            energy_integrator: Some(guard.energy.integrator()),
            // Same predicate `/-/ready` answers with, read under the same
            // lock acquisition as the data itself so the gauge cannot
            // disagree with the samples it is rendered alongside (issue
            // #324).
            ready: is_ready(&guard),
        });
        guard.metrics_body = Bytes::from(body);
    }

    let frame = Snapshot {
        schema: SNAPSHOT_SCHEMA_VERSION,
        timestamp: jiff::Timestamp::now()
            .strftime("%Y-%m-%dT%H:%M:%SZ")
            .to_string(),
        hostname: hostname.to_string(),
        gpus: Some(gpus),
        cpus: Some(cpus),
        memory: Some(memory),
        chassis: Some(chassis),
        processes: processes_enabled.then_some(processes),
        storage: Some(storage),
        errors: Vec::new(),
    };

    // `publish` is non-blocking with respect to receivers — a slow
    // SSE client cannot stall this loop (see `FrameBus::publish`).
    bus.publish(frame).await;
}

/// Integrate this tick's power samples into the energy accountant.
///
/// Mirrors `api::server::integrate_power_samples` before this extraction;
/// we keep the logic next to the loop that calls it so the two move
/// together.
pub(crate) fn integrate_power_samples(
    state: &mut AppState,
    gpus: &[GpuInfo],
    cpus: &[CpuInfo],
    chassis: &[ChassisInfo],
) {
    use crate::metrics::energy::EnergyKey;

    let now = Instant::now();

    // `None` is a CPU or chassis that was polled and had no reading.
    let mut samples: Vec<(EnergyKey, Option<f64>)> =
        Vec::with_capacity(gpus.len() + cpus.len() + chassis.len());
    // Devices with no power reading contribute no sample: the integrator's
    // "has this device ever been seen?" check is what drives the exporter's
    // omit-on-no-data behavior, and feeding it the unavailable sentinel would
    // accumulate negative joules (issue #325).
    for gpu in gpus {
        if let Some(watts) = gpu.power_consumption_reading() {
            samples.push((
                EnergyKey::gpu(gpu.hostname.clone(), gpu.uuid.clone()),
                Some(watts),
            ));
        } else {
            let key = EnergyKey::gpu(gpu.hostname.clone(), gpu.uuid.clone());
            state.energy.integrator_mut().note_seen(&key, now);
        }
    }
    for cpu in cpus {
        samples.push((EnergyKey::cpu(cpu.hostname.clone()), cpu.power_consumption));
    }
    for chassis in chassis {
        samples.push((
            EnergyKey::chassis(chassis.hostname.clone()),
            chassis.total_power_watts,
        ));
    }

    let wal_index = &mut state.energy_wal_replay;
    let integrator = state.energy.integrator_mut();
    for (key, watts) in samples {
        let Some(watts) = watts else {
            integrator.record_absence(&key, now);
            continue;
        };
        if !integrator.has_samples(&key) && !wal_index.is_empty() {
            wal_index.seed_if_matches(&key, integrator);
        }
        integrator.record_sample(key, now, watts);
    }
    state.finish_energy_cycle(now);
}

#[cfg(test)]
#[path = "collection_loop_tests.rs"]
mod tests;
