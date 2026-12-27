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

//! Tests for the api collection loop (issue #503): tick cadence, keeping
//! the async workers free, surviving a reader panic, and rendering the
//! `/metrics` body once per tick.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::extract::State;
use tokio::sync::RwLock;

use super::{
    Collected, CollectionReaders, LateGpuReader, integrate_power_samples, publish_tick,
    run_loop_with,
};
use crate::api::FrameBus;
use crate::api::handlers::{SharedState, metrics_handler};
use crate::api::metrics::render::{
    MetricsRenderInputs, RENDER_COUNT, render_prometheus_exposition,
};
use crate::app_state::AppState;
use crate::device::process_list::{CommandPolicy, ProcessPolicy, ProcessScope};
use crate::device::{
    ChassisInfo, ChassisReader, CpuInfo, GpuInfo, GpuReader, MemoryInfo, ProcessInfo,
};
use crate::metrics::energy::{EnergyAccountant, EnergyKey};
use crate::storage::disk_cache::DiskCache;

fn memory() -> MemoryInfo {
    MemoryInfo {
        index: 0,
        host_id: "node-1".to_string(),
        hostname: "node-1".to_string(),
        instance: "node-1".to_string(),
        total_bytes: 64 << 30,
        used_bytes: 16 << 30,
        available_bytes: 48 << 30,
        free_bytes: 40 << 30,
        buffers_bytes: 0,
        cached_bytes: 0,
        swap_total_bytes: 0,
        swap_used_bytes: 0,
        swap_free_bytes: 0,
        utilization: 25.0,
        time: String::new(),
    }
}

fn collected() -> Collected {
    Collected {
        gpus: Vec::new(),
        cpus: Vec::new(),
        memory: vec![memory()],
        processes: Vec::new(),
        chassis: Vec::new(),
        storage: Vec::new(),
    }
}

fn shared_state() -> SharedState {
    Arc::new(RwLock::new(AppState::default()))
}

async fn body_of(state: &SharedState) -> axum::body::Bytes {
    let response = metrics_handler(State(state.clone())).await;
    axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("metrics body")
}

/// Tick start times are `interval` apart even when a collection takes a
/// large part of the interval. With the old trailing sleep the period was
/// `interval + collection time`, 600 ms here.
///
/// Real time on purpose: the read phase runs on the blocking pool, and a
/// paused tokio clock does not advance while a blocking task is running.
#[tokio::test]
async fn tick_period_does_not_include_the_collection_time() {
    const INTERVAL: Duration = Duration::from_millis(400);
    const COLLECT: Duration = Duration::from_millis(200);

    let bus = FrameBus::new(INTERVAL, ProcessPolicy::default());
    let mut rx = bus.subscribe();
    let task = tokio::spawn(run_loop_with(
        shared_state(),
        bus.clone(),
        INTERVAL,
        "node-1".to_string(),
        false,
        || {
            std::thread::sleep(COLLECT);
            collected()
        },
    ));

    let mut published = Vec::new();
    for _ in 0..3 {
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("a frame within 5 s")
            .expect("bus open");
        published.push(Instant::now());
    }
    task.abort();

    for pair in published.windows(2) {
        let gap = pair[1] - pair[0];
        assert!(
            gap >= Duration::from_millis(300) && gap < Duration::from_millis(520),
            "publishes must be about {INTERVAL:?} apart, not interval + collection \
             ({:?}); got {gap:?}",
            INTERVAL + COLLECT
        );
    }
}

/// The read phase must not occupy an async worker: on a current-thread
/// runtime a 10 ms timer still fires on time while a collect blocks for
/// 500 ms. Before issue #503 the readers ran inside the async task, so the
/// timer could not fire until the collect returned.
#[tokio::test(flavor = "current_thread")]
async fn a_blocking_collect_leaves_the_async_worker_free() {
    let bus = FrameBus::new(Duration::from_secs(60), ProcessPolicy::default());
    let mut rx = bus.subscribe();
    let started = Instant::now();
    let task = tokio::spawn(run_loop_with(
        shared_state(),
        bus.clone(),
        Duration::from_secs(60),
        "node-1".to_string(),
        false,
        || {
            std::thread::sleep(Duration::from_millis(500));
            collected()
        },
    ));
    // Let the loop start its first tick and enter the blocking collect.
    tokio::task::yield_now().await;

    let timer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(10)).await;
        started.elapsed()
    });
    let fired_after = timer.await.expect("timer task");
    assert!(
        fired_after < Duration::from_millis(250),
        "a 10 ms timer fired after {fired_after:?}; the collect is blocking the worker"
    );

    // The collect was really in flight during that window.
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("a frame within 5 s")
        .expect("bus open");
    assert!(started.elapsed() >= Duration::from_millis(450));
    task.abort();
}

/// A panicking reader skips its tick; the loop keeps running and the next
/// tick publishes.
#[tokio::test]
async fn a_panicking_reader_does_not_end_the_loop() {
    let bus = FrameBus::new(Duration::from_millis(20), ProcessPolicy::default());
    let mut rx = bus.subscribe();
    let state = shared_state();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_in_loop = calls.clone();
    let task = tokio::spawn(run_loop_with(
        state.clone(),
        bus.clone(),
        Duration::from_millis(20),
        "node-1".to_string(),
        false,
        move || {
            if calls_in_loop.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("reader exploded (expected by this test)");
            }
            collected()
        },
    ));

    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("the tick after the panic must publish")
        .expect("bus open");
    assert!(calls.load(Ordering::SeqCst) >= 2);
    assert!(!task.is_finished(), "the loop must survive a reader panic");
    assert!(!state.read().await.loading);
    task.abort();
}

/// `/metrics` serves the body the tick rendered: one render for any number
/// of scrapes, byte-identical to the shared renderer on the same inputs,
/// and `all_smi_up` flips from 0 to 1 with the first tick.
#[tokio::test(flavor = "current_thread")]
async fn metrics_body_is_rendered_once_per_tick_not_per_scrape() {
    let state = shared_state();
    let bus = FrameBus::new(Duration::from_secs(3), ProcessPolicy::default());

    let before = body_of(&state).await;
    let before = std::str::from_utf8(&before).expect("utf-8");
    assert!(
        before
            .lines()
            .any(|l| l.starts_with("all_smi_up{") && l.ends_with(" 0")),
        "before the first tick the body reports all_smi_up 0:\n{before}"
    );

    let renders_before = RENDER_COUNT.with(|count| count.get());
    publish_tick(&state, &bus, "node-1", false, collected()).await;
    let first = body_of(&state).await;
    let second = body_of(&state).await;
    let renders = RENDER_COUNT.with(|count| count.get()) - renders_before;
    assert_eq!(
        renders, 1,
        "two scrapes after one tick must cost one render"
    );
    assert_eq!(
        first.as_ptr(),
        second.as_ptr(),
        "both scrapes must share the stored body"
    );

    let text = std::str::from_utf8(&first).expect("utf-8");
    assert!(
        text.lines()
            .any(|l| l.starts_with("all_smi_up{") && l.ends_with(" 1")),
        "{text}"
    );
    assert!(text.contains("all_smi_memory_total_bytes{"), "{text}");

    // Byte-identical to the shared renderer on the same inputs, which is
    // what keeps `snapshot --format prometheus` parity.
    let guard = state.read().await;
    let memory = [memory()];
    let expected = render_prometheus_exposition(&MetricsRenderInputs {
        gpu_info: &[],
        process_info: &[],
        cpu_info: &[],
        memory_info: &memory,
        storage_info: &[],
        runtime_environment: &guard.runtime_environment,
        chassis_info: &[],
        vgpu_info: &[],
        mig_info: &[],
        energy_integrator: Some(guard.energy.integrator()),
        ready: true,
    });
    assert_eq!(text, expected);

    // The frame published for the same tick carries the same data.
    let frame = bus.latest().await.expect("published frame");
    assert_eq!(frame.snapshot.memory.as_ref().map(Vec::len), Some(1));
    assert!(frame.snapshot.processes.is_none());
}

/// Issue #549: `/metrics` energy counters stand still while CPU and chassis
/// power have no reading, instead of jumping by the last reading times the
/// absence once it returns.
#[test]
fn unread_power_does_not_advance_the_energy_counters() {
    let mut state = AppState::new();
    state.energy = EnergyAccountant::new(Duration::from_millis(1));
    // Two polls without a reading, further apart than the gap threshold.
    for watts in [Some(60.0), None, None, Some(60.0)] {
        let cpu = CpuInfo {
            power_consumption: watts,
            ..CpuInfo::test_default()
        };
        let chassis = ChassisInfo {
            total_power_watts: watts,
            ..Default::default()
        };
        integrate_power_samples(&mut state, &[], &[cpu], &[chassis]);
        std::thread::sleep(Duration::from_millis(5));
    }
    let integrator = state.energy.integrator();
    for key in [EnergyKey::cpu(""), EnergyKey::chassis("")] {
        assert!(integrator.has_samples(&key));
        assert_eq!(integrator.lifetime_joules(&key), 0.0, "{key:?}");
    }
}

struct NoChassis;

impl ChassisReader for NoChassis {
    fn get_chassis_info(&self) -> Option<ChassisInfo> {
        None
    }
}

/// Reports one GPU process and lists no system processes.
struct OneProcess;

impl GpuReader for OneProcess {
    fn get_gpu_info(&self) -> Vec<GpuInfo> {
        Vec::new()
    }

    fn get_process_info(&self) -> Vec<ProcessInfo> {
        vec![ProcessInfo {
            device_id: 0,
            device_uuid: "GPU-A".to_string(),
            pid: 100,
            process_name: "python".to_string(),
            used_memory: 1024,
            cpu_percent: 1.0,
            memory_percent: 1.0,
            memory_rss: 0,
            memory_vms: 0,
            user: "alice".to_string(),
            state: "R".to_string(),
            start_time: "0".to_string(),
            cpu_time: 0,
            command: "python train.py".to_string(),
            ppid: 1,
            threads: 1,
            uses_gpu: true,
            priority: 20,
            nice_value: 0,
            gpu_utilization: 0.0,
        }]
    }
}

/// Reports this process as its only GPU process and lists system processes.
struct OwnProcess;

impl GpuReader for OwnProcess {
    fn get_gpu_info(&self) -> Vec<GpuInfo> {
        Vec::new()
    }

    fn get_process_info(&self) -> Vec<ProcessInfo> {
        let mut rows = OneProcess.get_process_info();
        rows[0].pid = std::process::id();
        rows
    }

    fn includes_system_processes(&self) -> bool {
        true
    }
}

/// The scope the server runs with decides which rows the loop collects
/// (issue #566).
#[test]
fn the_loop_collects_the_configured_process_scope() {
    for (scope, others_expected) in [(ProcessScope::Gpu, false), (ProcessScope::All, true)] {
        let readers = CollectionReaders {
            gpu_readers: std::sync::RwLock::new(vec![Arc::new(OwnProcess)]),
            late_gpu_reader: None,
            cpu_readers: Vec::new(),
            memory_readers: Vec::new(),
            chassis_reader: Box::new(NoChassis),
            disks: std::sync::Mutex::new(DiskCache::new()),
            hostname: "node-1".to_string(),
            process_policy: ProcessPolicy {
                enabled: true,
                scope,
                command: CommandPolicy::Full,
            },
        };
        let rows = readers.collect().processes;
        assert!(
            rows.iter()
                .any(|row| row.pid == std::process::id() && row.uses_gpu),
            "{scope}"
        );
        assert_eq!(
            rows.iter().any(|row| !row.uses_gpu),
            others_expected,
            "{scope}"
        );
    }
}

/// The command policy reaches `/metrics` and the published frame alike, and
/// leaves the label set the remote parser reads as it is (issue #566).
#[tokio::test]
async fn the_command_policy_applies_to_metrics_and_frames_alike() {
    for (command, expected) in [
        (CommandPolicy::Full, "python train.py"),
        (CommandPolicy::Argv0, "python"),
        (CommandPolicy::Omit, ""),
    ] {
        let policy = ProcessPolicy {
            enabled: true,
            scope: ProcessScope::Gpu,
            command,
        };
        let readers = CollectionReaders {
            gpu_readers: std::sync::RwLock::new(vec![Arc::new(OneProcess)]),
            late_gpu_reader: None,
            cpu_readers: Vec::new(),
            memory_readers: Vec::new(),
            chassis_reader: Box::new(NoChassis),
            disks: std::sync::Mutex::new(DiskCache::new()),
            hostname: "node-1".to_string(),
            process_policy: policy,
        };
        let state = shared_state();
        let bus = FrameBus::new(Duration::from_secs(3), policy);
        publish_tick(&state, &bus, "node-1", policy.enabled, readers.collect()).await;

        let frame = bus.latest().await.expect("a published frame");
        let rows = frame.snapshot.processes.as_ref().expect("process rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].command, expected);

        let body = body_of(&state).await;
        let body = std::str::from_utf8(&body).expect("utf-8");
        let labels = format!(
            "{{pid=\"100\", name=\"python\", user=\"alice\", device_id=\"0\", \
             gpu_index=\"0\", device_uuid=\"GPU-A\", command=\"{expected}\"}}"
        );
        for family in [
            "all_smi_process_memory_used_bytes",
            "all_smi_process_start_time_seconds",
            "all_smi_process_cpu_percent",
        ] {
            assert!(
                body.contains(&format!("{family}{labels} ")),
                "{family}{labels} missing in:\n{body}"
            );
        }
    }
}

/// The flush task evicts while it persists, because only it knows what the
/// WAL holds. Without one, the collection loop does.
/// Unix only: on Windows an `Instant` an hour ago may not exist.
#[cfg(unix)]
#[test]
fn a_cycle_evicts_idle_devices_unless_their_totals_are_persisted() {
    use crate::metrics::energy::EVICT_PRESSURE;
    for (persisting, left) in [(true, EVICT_PRESSURE), (false, 0)] {
        let mut state = AppState::new();
        state.energy_wal_persisting = persisting;
        state.fill_energy_with_idle_devices();
        integrate_power_samples(&mut state, &[], &[], &[]);
        assert_eq!(state.energy.integrator().iter_stats().count(), left);
    }
}

/// The TUI has no log output, so the warning is also a notification.
#[test]
fn refused_devices_are_reported_once() {
    use crate::metrics::energy::MAX_DEVICES;
    let mut state = AppState::new();
    let now = Instant::now();
    for i in 0..MAX_DEVICES + 10 {
        let key = EnergyKey::gpu("host", format!("uuid-{i}"));
        state.energy.integrator_mut().record_sample(key, now, 100.0);
    }
    state.finish_energy_cycle(now);
    let message = state.notifications.get_current_message().unwrap();
    assert!(message.contains("10000 devices tracked"), "{message}");

    state.notifications.clear();
    let refused = EnergyKey::gpu("host", "uuid-refused");
    state
        .energy
        .integrator_mut()
        .record_sample(refused, now, 1.0);
    state.finish_energy_cycle(now);
    assert!(!state.notifications.has_notification());
}

/// A device whose driver becomes ready after startup is picked up, with the
/// probes spaced by the back-off and none after the reader is attached.
#[test]
fn a_late_gpu_reader_is_attached_once_and_probed_with_back_off() {
    let start = Instant::now();
    let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let probes = Arc::new(AtomicUsize::new(0));
    let late = {
        let (ready, probes) = (ready.clone(), probes.clone());
        LateGpuReader::new(start, move || {
            probes.fetch_add(1, Ordering::SeqCst);
            ready
                .load(Ordering::SeqCst)
                .then(|| Box::new(OneProcess) as Box<dyn GpuReader>)
        })
    };
    let readers = Arc::new(CollectionReaders {
        gpu_readers: std::sync::RwLock::new(vec![Arc::new(OwnProcess)]),
        late_gpu_reader: Some(late),
        cpu_readers: Vec::new(),
        memory_readers: Vec::new(),
        chassis_reader: Box::new(NoChassis),
        disks: std::sync::Mutex::new(DiskCache::new()),
        hostname: "node-1".to_string(),
        process_policy: ProcessPolicy::default(),
    });
    let at = |secs: u64| {
        let count = readers
            .gpu_readers_at(start + Duration::from_secs(secs))
            .len();
        (count, probes.load(Ordering::SeqCst))
    };

    assert_eq!(at(0), (1, 0), "startup has just probed");
    assert_eq!(at(59), (1, 0));
    assert_eq!(at(60), (1, 1));
    assert_eq!(at(119), (1, 1), "inside the back-off");
    assert_eq!(at(120), (1, 2));

    ready.store(true, Ordering::SeqCst);
    assert_eq!(at(239), (1, 2), "the delay has doubled");
    assert_eq!(at(240), (2, 3));
    assert_eq!(at(100_000), (2, 3), "attached: no more probes");
}

/// A probe runs an external command, so the reader list must stay usable
/// while it does.
#[test]
fn the_reader_list_is_not_locked_during_a_late_probe() {
    let start = Instant::now();
    let slot: Arc<std::sync::OnceLock<std::sync::Weak<CollectionReaders>>> = Arc::default();
    let seen = Arc::new(AtomicUsize::new(0));
    let late = {
        let (slot, seen) = (slot.clone(), seen.clone());
        LateGpuReader::new(start, move || {
            let readers = slot.get()?.upgrade()?;
            if readers.gpu_readers.try_write().is_ok() {
                seen.fetch_add(1, Ordering::SeqCst);
            }
            None
        })
    };
    let readers = Arc::new(CollectionReaders {
        gpu_readers: std::sync::RwLock::new(Vec::new()),
        late_gpu_reader: Some(late),
        cpu_readers: Vec::new(),
        memory_readers: Vec::new(),
        chassis_reader: Box::new(NoChassis),
        disks: std::sync::Mutex::new(DiskCache::new()),
        hostname: "node-1".to_string(),
        process_policy: ProcessPolicy::default(),
    });
    assert!(slot.set(Arc::downgrade(&readers)).is_ok());

    readers.gpu_readers_at(start + LateGpuReader::INITIAL_BACKOFF);
    assert_eq!(seen.load(Ordering::SeqCst), 1);
}
