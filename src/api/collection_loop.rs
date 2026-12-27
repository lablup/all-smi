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
//! ioctls, sysfs, CLI fallbacks, the disk capacity refresh), so the read
//! phase of a tick runs on the blocking pool and never on an async worker.
//! The async side only takes the `AppState` write lock, integrates energy,
//! renders the `/metrics` body once, and publishes the frame.
//!
//! The read phase goes through [`collect_once_gated`] (issue #572): each
//! section has its own blocking task and a timeout. A call that never returns
//! delays one tick by that timeout and then costs its section and one thread.
//! The section is absent from `/metrics` and the frame until the call
//! returns. Its last readings are not repeated, because nothing would tell
//! them from current ones.
//!
//! A reader that is slower than the timeout but does return delays a tick
//! each time it is called again, and with it every other section.

use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use crate::api::FrameBus;
use crate::api::collection_health::CollectionHealth;
use crate::api::handlers::SharedState;
use crate::api::handlers::ready::is_ready;
use crate::api::metrics::render::{MetricsRenderInputs, render_prometheus_exposition};
use crate::app_state::AppState;
use crate::cli::SnapshotIncludes;
use crate::device::process_list::{ProcessPolicy, ProcessTable, apply_process_policy};
use crate::device::readers::common_cache::RetryGate;
use crate::device::{
    ChassisInfo, ChassisReader, CpuInfo, CpuReader, GpuInfo, GpuReader, MemoryInfo, MemoryReader,
    ProcessInfo, create_chassis_reader, get_cpu_readers, get_gpu_readers, get_memory_readers,
};
use crate::metrics::energy::EnergyScope;
use crate::metrics::gpu_readings::no_chassis_power;
use crate::snapshot::{
    SectionGate, Snapshot, SnapshotCollector, SnapshotError, collect_once_gated,
};
use crate::storage::disk_cache::DiskCache;
use crate::storage::info::StorageInfo;
use crate::utils::get_hostname;

/// Overrides how long a section may take before it counts as hung.
const SECTION_TIMEOUT_ENV: &str = "ALL_SMI_API_SECTION_TIMEOUT_SECS";

/// How long one section of a tick may take.
///
/// Far above the interval, because it is meant for a hang: a first collection
/// on Windows can take more than 10 s. It is also how old the other sections
/// can get while one is waited for.
pub(crate) fn section_timeout(interval: Duration) -> Duration {
    let raw = std::env::var_os(SECTION_TIMEOUT_ENV);
    section_timeout_from(
        interval,
        raw.as_ref().map(|v| v.to_string_lossy()).as_deref(),
    )
}

fn section_timeout_from(interval: Duration, raw: Option<&str>) -> Duration {
    let computed = interval
        .saturating_mul(10)
        .clamp(Duration::from_secs(30), Duration::from_secs(300));
    match raw.map(str::trim).filter(|v| !v.is_empty()) {
        None => computed,
        Some(raw) => match raw.parse::<u64>() {
            Ok(secs) if (1..=3600).contains(&secs) => Duration::from_secs(secs),
            _ => {
                tracing::warn!(
                    "{SECTION_TIMEOUT_ENV}: ignoring {raw:?}, expected 1 to 3600 seconds; using \
                     {} s",
                    computed.as_secs()
                );
                computed
            }
        },
    }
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
/// `&mut self`, hence the mutex. Only the storage section takes it, and the
/// loop's [`SectionGate`] keeps that section to one call at a time, so it is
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
    /// Kept between ticks so that not every one reads all processes in full.
    processes: ProcessTable,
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
            processes: ProcessTable::default(),
        }
    }

    /// The GPU readers for a tick at `now`, with a late one added if its
    /// device has appeared. Only the GPU section calls this, so a probe costs
    /// no other section time.
    fn gpu_readers_at(&self, now: Instant) -> Vec<Arc<dyn GpuReader>> {
        let late = self.late_gpu_reader.as_ref().and_then(|l| l.take(now));
        if let Some(reader) = late {
            tracing::info!("collection loop: a GPU became available after startup");
            self.gpu_readers
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .push(Arc::from(reader));
        }
        self.current_gpu_readers()
    }

    fn current_gpu_readers(&self) -> Vec<Arc<dyn GpuReader>> {
        self.gpu_readers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl SnapshotCollector for CollectionReaders {
    fn hostname(&self) -> String {
        self.hostname.clone()
    }

    fn collect_gpus(&self) -> Vec<GpuInfo> {
        self.gpu_readers_at(Instant::now())
            .iter()
            .flat_map(|reader| reader.get_gpu_info())
            .collect()
    }

    fn collect_cpus(&self) -> Vec<CpuInfo> {
        self.cpu_readers
            .iter()
            .flat_map(|reader| reader.get_cpu_info())
            .collect()
    }

    fn collect_memory(&self) -> Vec<MemoryInfo> {
        self.memory_readers
            .iter()
            .flat_map(|reader| reader.get_memory_info())
            .collect()
    }

    /// Chassis-level info (DMI, thermals, power). `collect_once_gated` fills
    /// a missing total power from the GPUs.
    fn collect_chassis(&self) -> Vec<ChassisInfo> {
        self.chassis_reader.get_chassis_info().into_iter().collect()
    }

    /// The process list for this tick, under the server's scope and command
    /// policy (issue #566).
    ///
    /// Deliberately the single place the loop assembles processes, so a
    /// different process source can replace this one call.
    fn collect_processes(&self) -> Vec<ProcessInfo> {
        let mut rows = self
            .processes
            .collect(&self.current_gpu_readers(), self.process_policy.scope);
        apply_process_policy(&mut rows, &self.process_policy);
        rows
    }

    fn collect_storage(&self) -> Vec<StorageInfo> {
        match self.disks.lock() {
            Ok(mut disks) => disks.storage_info(&self.hostname),
            // A reader panic on an earlier tick poisoned the cache. Its
            // state is a plain mount list, so keep using it.
            Err(poisoned) => poisoned.into_inner().storage_info(&self.hostname),
        }
    }
}

/// Run the collection loop forever. Caller spawns this as a tokio task and
/// supervises it with [`supervise_collection_loop`].
///
/// Each tick:
///
/// 1. Reads every section on the blocking pool, each for at most
///    `section_timeout`.
/// 2. Integrates power samples into the energy accountant so Prometheus
///    counters remain monotonic.
/// 3. Renders the `/metrics` exposition once and stores it in `AppState`,
///    so a scrape is a pointer clone (issue #503).
/// 4. Publishes the [`Snapshot`] through the [`FrameBus`] so `/events` and
///    `/snapshot` both see the same frame.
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
    health: Arc<CollectionHealth>,
    interval: Duration,
    section_timeout: Duration,
    process_policy: ProcessPolicy,
) {
    let mut build = tokio::task::spawn_blocking(move || CollectionReaders::new(process_policy));
    let built = match tokio::time::timeout(section_timeout, &mut build).await {
        Ok(built) => built,
        Err(_) => {
            tracing::warn!(
                "collection loop: building the device readers has taken more than {} s; no data \
                 until it is done",
                section_timeout.as_secs()
            );
            build.await
        }
    };
    let readers = match built {
        Ok(readers) => Arc::new(readers),
        Err(e) => {
            tracing::error!("collection loop: building the device readers failed: {e}");
            return;
        }
    };
    run_loop_with(
        state,
        bus,
        health,
        interval,
        section_timeout,
        process_policy.enabled,
        readers,
    )
    .await;
}

/// Wait for the collection loop to end, which it never does on its own, and
/// take the server down with it (issue #572).
///
/// `shut_down` starts the ordinary drain and WAL flush; the process then
/// exits with a failure status and the service manager restarts it. The loop
/// is not restarted in here, because the readers and the vendor libraries
/// behind them may be in an unknown state.
pub(crate) async fn supervise_collection_loop(
    task: JoinHandle<()>,
    health: Arc<CollectionHealth>,
    shut_down: impl FnOnce(),
) {
    match task.await {
        Ok(()) => tracing::error!("the collection loop returned; shutting down"),
        Err(e) => tracing::error!("the collection loop failed: {e}; shutting down"),
    }
    health.mark_loop_ended();
    shut_down();
}

/// The loop itself, with the readers injected so tests can drive it with a
/// fake set.
///
/// Ticks come from a [`tokio::time::interval`], so tick start times are
/// `interval` apart regardless of how long a collection takes (the old
/// trailing sleep made the period `interval + collection time`). With
/// [`MissedTickBehavior::Delay`], a collection that overruns the interval
/// makes the ticks run back to back instead of bursting to catch up. The
/// first tick fires immediately.
///
/// A tick that waits for a hung section lasts `section_timeout`. Later ones
/// skip that section at once until the call returns.
pub(crate) async fn run_loop_with(
    state: SharedState,
    bus: FrameBus,
    health: Arc<CollectionHealth>,
    interval: Duration,
    section_timeout: Duration,
    processes_enabled: bool,
    collector: Arc<dyn SnapshotCollector>,
) {
    // `tokio::time::interval` panics on a zero period.
    let mut ticker = tokio::time::interval(interval.max(Duration::from_millis(1)));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

    let gate = SectionGate::with_caller_logging();
    let includes = SnapshotIncludes {
        gpu: true,
        cpu: true,
        memory: true,
        chassis: true,
        process: processes_enabled,
        storage: true,
    };
    let mut failing = Vec::new();

    loop {
        ticker.tick().await;
        let started = Instant::now();
        let snapshot =
            collect_once_gated(collector.clone(), &includes, section_timeout, &gate).await;
        let changes = section_changes(&mut failing, &snapshot.errors);
        changes.recovered.iter().for_each(|c| tracing::info!("{c}"));
        changes.failed.iter().for_each(|c| tracing::warn!("{c}"));
        publish_tick(&state, &bus, &health, started, snapshot).await;
    }
}

/// Log lines for the sections that started to fail or came back since
/// the previous tick, not one per tick in between.
struct SectionChanges {
    failed: Vec<String>,
    recovered: Vec<String>,
}

/// Compare `errors` with the sections in `failing`, and update those.
fn section_changes(failing: &mut Vec<String>, errors: &[SnapshotError]) -> SectionChanges {
    let mut changes = SectionChanges {
        failed: Vec::new(),
        recovered: Vec::new(),
    };
    failing.retain(|section| {
        let still = errors.iter().any(|e| e.section == *section);
        if !still {
            changes.recovered.push(format!(
                "collection loop: section {section} is collected again"
            ));
        }
        still
    });
    for error in errors {
        if !failing.contains(&error.section) {
            changes.failed.push(format!(
                "collection loop: section {} has no data ({}): {}",
                error.section, error.kind, error.message
            ));
            failing.push(error.section.clone());
        }
    }
    changes
}

/// The async half of a tick: account energy, render `/metrics`, publish.
///
/// `started` is when collecting `snapshot` began. A section that failed is
/// absent from the body and the frame.
pub(crate) async fn publish_tick(
    state: &SharedState,
    bus: &FrameBus,
    health: &CollectionHealth,
    started: Instant,
    snapshot: Snapshot,
) {
    let duration = started.elapsed();
    let gpus = snapshot.gpus.as_deref().unwrap_or(&[]);
    let cpus = snapshot.cpus.as_deref().unwrap_or(&[]);
    let chassis = snapshot.chassis.as_deref().unwrap_or(&[]);

    // Render while holding the write lock, after the energy integration,
    // so the stored body is consistent with the counters it prints. The
    // device vectors are read from the snapshot: `/metrics` no longer reads
    // them out of `AppState`, so nothing here needs a clone.
    {
        let mut guard = state.write().await;
        if guard.loading {
            guard.loading = false;
        }
        note_failed_sections(&mut guard, started, &snapshot);
        integrate_power_samples(&mut guard, gpus, cpus, chassis);
        // Before rendering, so the body reports the tick it belongs to, and
        // under the lock, so a scrape that sees the new verdict waits for
        // the new body.
        health.record_tick(duration, &snapshot.errors);
        let stats = health.stats();
        let body = render_prometheus_exposition(&MetricsRenderInputs {
            gpu_info: gpus,
            process_info: snapshot.processes.as_deref().unwrap_or(&[]),
            cpu_info: cpus,
            memory_info: snapshot.memory.as_deref().unwrap_or(&[]),
            storage_info: snapshot.storage.as_deref().unwrap_or(&[]),
            runtime_environment: &guard.runtime_environment,
            chassis_info: chassis,
            vgpu_info: &guard.vgpu_info,
            mig_info: &guard.mig_info,
            energy_integrator: Some(guard.energy.integrator()),
            ready: is_ready(&guard),
            collection: Some(&stats),
        });
        guard.metrics_body = Bytes::from(body);
    }

    // `publish` is non-blocking with respect to receivers — a slow
    // SSE client cannot stall this loop (see `FrameBus::publish`).
    bus.publish(snapshot).await;
}

/// Tell the energy integrator which devices gave no answer in this tick.
///
/// A section that timed out has been silent since the tick started, so its
/// absence begins there. Otherwise an outage would be charged for up to the
/// section timeout before it counts as one.
fn note_failed_sections(state: &mut AppState, started: Instant, snapshot: &Snapshot) {
    let now = Instant::now();
    let integrator = state.energy.integrator_mut();
    for error in &snapshot.errors {
        let scopes: &[EnergyScope] = match error.section.as_str() {
            // Chassis power is the GPU total on hosts that do not measure it.
            "gpu" if no_chassis_power(snapshot.chassis.as_deref().unwrap_or(&[])) => {
                &[EnergyScope::Gpu, EnergyScope::Chassis]
            }
            "gpu" => &[EnergyScope::Gpu],
            "cpu" => &[EnergyScope::Cpu],
            "chassis" => &[EnergyScope::Chassis],
            _ => &[],
        };
        for scope in scopes {
            if error.kind == "timeout" {
                integrator.record_scope_absence(*scope, started);
            }
            integrator.record_scope_absence(*scope, now);
        }
    }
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
