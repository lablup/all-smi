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

//! Tests for the api collection loop (issues #503 and #572): tick cadence,
//! keeping the async workers free, surviving a reader that panics or hangs,
//! rendering the `/metrics` body once per tick, and supervision.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use axum::extract::State;
use tokio::sync::RwLock;
use tokio::task::JoinHandle;

use super::{
    CollectionReaders, LateGpuReader, integrate_power_samples, publish_tick, run_loop_with,
    section_changes, section_timeout_from, supervise_collection_loop,
};
use crate::api::FrameBus;
use crate::api::collection_health::{CollectionHealth, Readiness};
use crate::api::frame_bus::LatestFrame;
use crate::api::handlers::{SharedState, metrics_handler};
use crate::api::latch::Latch;
use crate::api::metrics::render::{
    MetricsRenderInputs, RENDER_COUNT, render_prometheus_exposition,
};
use crate::app_state::AppState;
use crate::device::process_list::{CommandPolicy, ProcessPolicy, ProcessScope};
use crate::device::{
    ChassisInfo, ChassisReader, CpuInfo, GpuInfo, GpuReader, MemoryInfo, ProcessInfo,
};
use crate::metrics::energy::{EnergyAccountant, EnergyKey};
use crate::snapshot::{Snapshot, SnapshotCollector, SnapshotError};
use crate::storage::disk_cache::DiskCache;
use crate::storage::info::StorageInfo;

/// Far above what a healthy fake section needs, also on a loaded machine.
const PATIENCE: Duration = Duration::from_secs(20);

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

/// A fake reader set with one CPU, one memory row and an injected GPU read.
struct FakeCollector<F> {
    gpu: F,
}

impl<F: Fn() -> Vec<GpuInfo> + Send + Sync> SnapshotCollector for FakeCollector<F> {
    fn hostname(&self) -> String {
        "node-1".to_string()
    }
    fn collect_gpus(&self) -> Vec<GpuInfo> {
        (self.gpu)()
    }
    fn collect_cpus(&self) -> Vec<CpuInfo> {
        vec![CpuInfo::test_default()]
    }
    fn collect_memory(&self) -> Vec<MemoryInfo> {
        vec![memory()]
    }
    fn collect_chassis(&self) -> Vec<ChassisInfo> {
        Vec::new()
    }
    fn collect_processes(&self) -> Vec<ProcessInfo> {
        Vec::new()
    }
    fn collect_storage(&self) -> Vec<StorageInfo> {
        Vec::new()
    }
}

/// What a tick collected when every section answered: one memory row.
fn collected() -> Snapshot {
    Snapshot {
        gpus: Some(Vec::new()),
        cpus: Some(Vec::new()),
        memory: Some(vec![memory()]),
        chassis: Some(Vec::new()),
        storage: Some(Vec::new()),
        ..Snapshot::new("node-1".to_string())
    }
}

fn gpu(power: f64) -> GpuInfo {
    GpuInfo {
        uuid: "GPU-A".to_string(),
        time: String::new(),
        name: "Test GPU".to_string(),
        device_type: "GPU".to_string(),
        host_id: "node-1".to_string(),
        hostname: "node-1".to_string(),
        instance: "node-1".to_string(),
        utilization: 12.0,
        ane_utilization: 0.0,
        dla_utilization: None,
        tensorcore_utilization: None,
        temperature: 48,
        used_memory: 1024,
        total_memory: 24576,
        frequency: 500,
        power_consumption: power,
        gpu_core_count: None,
        temperature_threshold_slowdown: None,
        temperature_threshold_shutdown: None,
        temperature_threshold_max_operating: None,
        temperature_threshold_acoustic: None,
        performance_state: None,
        fan_speed_rpm: None,
        numa_node_id: None,
        gsp_firmware_mode: None,
        gsp_firmware_version: None,
        nvlink_remote_devices: Vec::new(),
        gpm_metrics: None,
        detail: Default::default(),
    }
}

fn shared_state() -> SharedState {
    Arc::new(RwLock::new(AppState::default()))
}

fn health() -> Arc<CollectionHealth> {
    let interval = Duration::from_secs(3);
    Arc::new(CollectionHealth::new(interval, 10 * interval, false))
}

/// Run the loop with `collector` and a section timeout no test reaches.
fn spawn_loop(
    state: SharedState,
    bus: &FrameBus,
    interval: Duration,
    processes_enabled: bool,
    collector: impl SnapshotCollector + 'static,
) -> JoinHandle<()> {
    tokio::spawn(run_loop_with(
        state,
        bus.clone(),
        health(),
        interval,
        PATIENCE,
        processes_enabled,
        Arc::new(collector),
    ))
}

async fn next_frame(rx: &mut tokio::sync::broadcast::Receiver<LatestFrame>) -> Arc<Snapshot> {
    tokio::time::timeout(PATIENCE, rx.recv())
        .await
        .expect("the loop keeps publishing")
        .expect("bus open")
        .snapshot
}

async fn body_of(state: &SharedState, health: &Arc<CollectionHealth>) -> axum::body::Bytes {
    let response = metrics_handler(State(state.clone()), State(health.clone())).await;
    axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("metrics body")
}

async fn body_text(state: &SharedState, health: &Arc<CollectionHealth>) -> String {
    String::from_utf8(body_of(state, health).await.to_vec()).expect("utf-8")
}

/// The value of the one sample line that starts with `prefix`.
fn sample(body: &str, prefix: &str) -> f64 {
    let lines: Vec<&str> = body.lines().filter(|l| l.starts_with(prefix)).collect();
    assert_eq!(lines.len(), 1, "{prefix} in:\n{body}");
    lines[0].rsplit(' ').next().unwrap().parse().unwrap()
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
    let gpu = || {
        std::thread::sleep(COLLECT);
        Vec::new()
    };
    let task = spawn_loop(shared_state(), &bus, INTERVAL, false, FakeCollector { gpu });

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
    let gpu = || {
        std::thread::sleep(Duration::from_millis(500));
        Vec::new()
    };
    let interval = Duration::from_secs(60);
    let task = spawn_loop(shared_state(), &bus, interval, false, FakeCollector { gpu });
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

/// A panicking reader costs its section for that tick; the loop keeps
/// running and the next tick has the section again.
#[tokio::test]
async fn a_panicking_reader_does_not_end_the_loop() {
    let interval = Duration::from_millis(20);
    let bus = FrameBus::new(interval, ProcessPolicy::default());
    let mut rx = bus.subscribe();
    let state = shared_state();
    let calls = AtomicUsize::new(0);
    let gpu = move || {
        if calls.fetch_add(1, Ordering::SeqCst) == 0 {
            panic!("reader exploded (expected by this test)");
        }
        vec![gpu(60.0)]
    };
    let task = spawn_loop(state.clone(), &bus, interval, false, FakeCollector { gpu });

    let first = next_frame(&mut rx).await;
    assert!(first.gpus.is_none());
    assert_eq!(first.memory.as_ref().map(Vec::len), Some(1));
    assert_eq!(first.errors.len(), 1);
    assert_eq!(
        (&*first.errors[0].section, &*first.errors[0].kind),
        ("gpu", "panic")
    );
    let second = next_frame(&mut rx).await;
    assert_eq!(second.gpus.as_ref().map(Vec::len), Some(1));
    assert!(second.errors.is_empty());
    assert!(!task.is_finished(), "the loop must survive a reader panic");
    assert!(!state.read().await.loading);
    task.abort();
}

/// Issue #572: a GPU read that never returns costs the GPU section, not the
/// loop, and the section is back once the read returns.
///
/// Real time, because a paused tokio clock does not advance on its own while
/// a blocking task runs, and the hung read is one.
#[tokio::test]
async fn a_hung_section_does_not_stop_the_loop_and_comes_back() {
    let interval = Duration::from_millis(50);
    let section_timeout = Duration::from_secs(1);
    let bus = FrameBus::new(interval, ProcessPolicy::default());
    let mut rx = bus.subscribe();
    let state = shared_state();
    let health = Arc::new(CollectionHealth::new(interval, PATIENCE, false));
    let entries = Arc::new(AtomicUsize::new(0));
    // The read blocks until `release` is dropped, and never again after that.
    let (release, blocked) = mpsc::channel::<()>();
    let blocked = Mutex::new(blocked);
    let entered = entries.clone();
    let gpu = move || {
        entered.fetch_add(1, Ordering::SeqCst);
        let _ = blocked.lock().unwrap().recv();
        vec![gpu(60.0)]
    };
    let task = tokio::spawn(run_loop_with(
        state.clone(),
        bus.clone(),
        health.clone(),
        interval,
        section_timeout,
        false,
        Arc::new(FakeCollector { gpu }),
    ));

    let started = Instant::now();
    for kind in ["timeout", "busy", "busy"] {
        let frame = next_frame(&mut rx).await;
        assert!(frame.gpus.is_none());
        assert_eq!(frame.cpus.as_ref().map(Vec::len), Some(1));
        assert_eq!(frame.memory.as_ref().map(Vec::len), Some(1));
        let errors: Vec<(&str, &str)> = frame
            .errors
            .iter()
            .map(|e| (&*e.section, &*e.kind))
            .collect();
        assert_eq!(errors, [("gpu", kind)]);
    }
    let took = started.elapsed();
    assert!(
        took >= section_timeout && took < 3 * section_timeout,
        "only the first tick waits for the hung section, took {took:?}"
    );
    assert_eq!(entries.load(Ordering::SeqCst), 1, "entered once");

    assert_eq!(health.readiness(), Readiness::Ready);
    let body = body_text(&state, &health).await;
    assert_eq!(sample(&body, "all_smi_up{"), 1.0);
    assert!(body.contains("all_smi_memory_total_bytes{"), "{body}");
    assert!(!body.contains("all_smi_gpu_"), "{body}");
    let errors = |body: &str, kind: &str| {
        let hostname = crate::utils::get_hostname();
        sample(
            body,
            &format!(
                "all_smi_collection_section_errors_total{{instance=\"{hostname}\", \
                 hostname=\"{hostname}\", section=\"gpu\", kind=\"{kind}\"}}"
            ),
        )
    };
    assert_eq!(errors(&body, "timeout"), 1.0);
    assert!(errors(&body, "busy") >= 1.0);

    drop(release);
    let recovered = tokio::time::timeout(PATIENCE, async {
        loop {
            let frame = next_frame(&mut rx).await;
            if frame.gpus.is_some() {
                return frame;
            }
        }
    })
    .await
    .expect("the section comes back");
    assert_eq!(recovered.gpus.as_ref().map(Vec::len), Some(1));
    assert!(recovered.errors.is_empty());
    let body = body_text(&state, &health).await;
    assert!(body.contains("all_smi_gpu_utilization{"), "{body}");
    assert_eq!(errors(&body, "timeout"), 1.0);
    task.abort();
}

/// Issue #572: the loop ending is what the supervisor exists for, whether it
/// returned or panicked.
#[tokio::test]
async fn the_supervisor_shuts_down_when_the_loop_ends() {
    for panics in [false, true] {
        let health = health();
        health.record_tick(Duration::ZERO, &[]);
        let fatal = Latch::new();
        let raise = fatal.clone();
        let task = tokio::spawn(async move {
            assert!(!panics, "loop exploded (expected by this test)");
        });
        supervise_collection_loop(task, health.clone(), move || raise.trigger()).await;
        assert!(fatal.is_triggered());
        assert_eq!(health.readiness(), Readiness::LoopEnded);

        let body = body_text(&shared_state(), &health).await;
        assert_eq!(sample(&body, "all_smi_up{"), 0.0);
    }

    // A running loop is left alone.
    let (health, fatal) = (health(), Latch::new());
    let raise = fatal.clone();
    let task = tokio::spawn(std::future::pending());
    let supervisor = tokio::spawn(supervise_collection_loop(task, health.clone(), move || {
        raise.trigger()
    }));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!supervisor.is_finished() && !fatal.is_triggered());
    assert_eq!(health.readiness(), Readiness::Starting);
    supervisor.abort();
}

#[test]
fn the_section_timeout_follows_the_interval_unless_it_is_set() {
    let secs = Duration::from_secs;
    for (interval, expected) in [(1, 30), (3, 30), (5, 50), (30, 300), (3600, 300)] {
        assert_eq!(
            section_timeout_from(secs(interval), None),
            secs(expected),
            "{interval}"
        );
    }
    for (raw, expected) in [("1", 1), (" 45 ", 45), ("3600", 3600)] {
        assert_eq!(section_timeout_from(secs(3), Some(raw)), secs(expected));
    }
    for ignored in ["", "0", "3601", "-1", "2.5", "10s"] {
        assert_eq!(
            section_timeout_from(secs(3), Some(ignored)),
            secs(30),
            "{ignored:?}"
        );
    }
}

/// A tick with every section answered except the GPUs.
fn without_gpus() -> Snapshot {
    Snapshot {
        gpus: None,
        errors: vec![SnapshotError {
            section: "gpu".to_string(),
            kind: "busy".to_string(),
            message: String::new(),
        }],
        ..collected()
    }
}

/// Issue #572: the time a section gives no answer is not charged at the last
/// reading once it does, and its counters are absent meanwhile.
#[tokio::test]
async fn a_failed_section_does_not_advance_energy() {
    let state = shared_state();
    let bus = FrameBus::new(Duration::from_secs(3), ProcessPolicy::default());
    let (health, key) = (health(), EnergyKey::gpu("node-1", "GPU-A"));
    {
        let mut state = state.write().await;
        state.energy = EnergyAccountant::new(Duration::from_millis(1));
        state
            .energy
            .integrator_mut()
            .seed_lifetime(key.clone(), 500.0);
        for key in [EnergyKey::cpu("node-1"), EnergyKey::chassis("node-1")] {
            state.energy.integrator_mut().seed_lifetime(key, 500.0);
        }
    }
    // A chassis whose power is the GPU total, as the collection fills it.
    let chassis = |total_power_watts| {
        Some(vec![ChassisInfo {
            hostname: "node-1".to_string(),
            total_power_watts,
            ..Default::default()
        }])
    };
    let with_gpu = || Snapshot {
        gpus: Some(vec![gpu(60.0)]),
        chassis: chassis(Some(60.0)),
        ..collected()
    };
    let without_gpus = || Snapshot {
        chassis: chassis(None),
        ..without_gpus()
    };
    // Two ticks without an answer, further apart than the gap threshold.
    for (snapshot, exported) in [
        (with_gpu(), true),
        (without_gpus(), false),
        (without_gpus(), false),
        (with_gpu(), true),
    ] {
        publish_tick(&state, &bus, &health, Instant::now(), snapshot).await;
        for key in [&key, &EnergyKey::chassis("node-1")] {
            let joules = state.read().await.energy.integrator().lifetime_joules(key);
            assert_eq!(joules, 500.0, "{key:?}");
        }
        let body = body_text(&state, &health).await;
        assert_eq!(body.contains("scope=\"gpu\""), exported, "{body}");
        assert_eq!(body.contains("scope=\"chassis\""), exported, "{body}");
        assert!(body.contains("scope=\"cpu\""), "{body}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Issue #572: a section that timed out was silent for the whole tick, so an
/// outage that only that tick saw is not charged either.
#[tokio::test]
async fn the_tick_that_timed_out_is_part_of_the_outage() {
    let state = shared_state();
    state.write().await.energy = EnergyAccountant::new(Duration::from_millis(1));
    let (health, bus) = (
        health(),
        FrameBus::new(Duration::from_secs(3), ProcessPolicy::default()),
    );
    let chassis = |total_power_watts| {
        Some(vec![ChassisInfo {
            hostname: "node-1".to_string(),
            total_power_watts,
            ..Default::default()
        }])
    };
    let good = || Snapshot {
        gpus: Some(vec![gpu(60.0)]),
        chassis: chassis(Some(60.0)),
        ..collected()
    };
    let mut timed_out = Snapshot {
        chassis: chassis(None),
        ..without_gpus()
    };
    timed_out.errors[0].kind = "timeout".to_string();

    publish_tick(&state, &bus, &health, Instant::now(), good()).await;
    let started = Instant::now();
    tokio::time::sleep(Duration::from_millis(5)).await;
    publish_tick(&state, &bus, &health, started, timed_out).await;
    publish_tick(&state, &bus, &health, Instant::now(), good()).await;
    let state = state.read().await;
    for key in [
        EnergyKey::gpu("node-1", "GPU-A"),
        EnergyKey::chassis("node-1"),
    ] {
        assert!(state.energy.integrator().has_samples(&key));
        assert_eq!(
            state.energy.integrator().lifetime_joules(&key),
            0.0,
            "{key:?}"
        );
    }
}

/// Issue #572: a reader that times out again and again is logged when that
/// starts and when it ends.
#[test]
fn a_failing_section_is_logged_when_it_starts_and_ends() {
    let failed = |kind: &str| SnapshotError {
        section: "gpu".to_string(),
        kind: kind.to_string(),
        message: "why".to_string(),
    };
    let mut failing = Vec::new();
    let first = section_changes(&mut failing, &[failed("timeout")]);
    assert_eq!(
        first.failed,
        ["collection loop: section gpu has no data (timeout): why"]
    );
    assert!(first.recovered.is_empty());
    for kind in ["busy", "timeout", "timeout"] {
        let next = section_changes(&mut failing, &[failed(kind)]);
        assert!(next.failed.is_empty() && next.recovered.is_empty());
    }
    let last = section_changes(&mut failing, &[]);
    assert!(last.failed.is_empty());
    assert_eq!(
        last.recovered,
        ["collection loop: section gpu is collected again"]
    );
}

/// Issue #572: devices of a section that gives no answer are not idle.
/// Unix only: on Windows an `Instant` an hour ago may not exist.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_section_does_not_evict_its_devices() {
    use crate::metrics::energy::EVICT_PRESSURE;
    let bus = FrameBus::new(Duration::from_secs(3), ProcessPolicy::default());
    for (snapshot, left) in [(without_gpus(), EVICT_PRESSURE), (collected(), 0)] {
        let state = shared_state();
        state.write().await.fill_energy_with_idle_devices();
        publish_tick(&state, &bus, &health(), Instant::now(), snapshot).await;
        let state = state.read().await;
        assert_eq!(state.energy.integrator().iter_stats().count(), left);
    }
}

/// `/metrics` serves the body the tick rendered: one render for any number
/// of scrapes, byte-identical to the shared renderer on the same inputs,
/// and `all_smi_up` flips from 0 to 1 with the first tick.
#[tokio::test(flavor = "current_thread")]
async fn metrics_body_is_rendered_once_per_tick_not_per_scrape() {
    let state = shared_state();
    let health = health();
    let bus = FrameBus::new(Duration::from_secs(3), ProcessPolicy::default());

    let before = body_of(&state, &health).await;
    let before = std::str::from_utf8(&before).expect("utf-8");
    assert!(
        before
            .lines()
            .any(|l| l.starts_with("all_smi_up{") && l.ends_with(" 0")),
        "before the first tick the body reports all_smi_up 0:\n{before}"
    );

    let renders_before = RENDER_COUNT.with(|count| count.get());
    publish_tick(&state, &bus, &health, Instant::now(), collected()).await;
    let first = body_of(&state, &health).await;
    let second = body_of(&state, &health).await;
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

    assert!(text.contains("all_smi_last_collection_timestamp_seconds{"));

    // Byte-identical to the shared renderer on the same inputs, which is
    // what keeps `snapshot --format prometheus` parity.
    let guard = state.read().await;
    let memory = [memory()];
    let stats = health.stats();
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
        collection: Some(&stats),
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

/// The loop's collector with `gpu_reader` as its only reader.
fn readers_with(gpu_reader: Box<dyn GpuReader>, policy: ProcessPolicy) -> CollectionReaders {
    CollectionReaders {
        gpu_readers: std::sync::RwLock::new(vec![Arc::from(gpu_reader)]),
        late_gpu_reader: None,
        cpu_readers: Vec::new(),
        memory_readers: Vec::new(),
        chassis_reader: Box::new(NoChassis),
        disks: std::sync::Mutex::new(DiskCache::new()),
        hostname: "node-1".to_string(),
        process_policy: policy,
        processes: Default::default(),
    }
}

/// The first tick of the loop over `gpu_reader` under `policy`.
async fn first_tick(
    gpu_reader: Box<dyn GpuReader>,
    policy: ProcessPolicy,
) -> (Arc<Snapshot>, String) {
    let readers = readers_with(gpu_reader, policy);
    let state = shared_state();
    let interval = Duration::from_secs(60);
    let bus = FrameBus::new(interval, policy);
    let mut rx = bus.subscribe();
    let task = spawn_loop(state.clone(), &bus, interval, policy.enabled, readers);
    let frame = next_frame(&mut rx).await;
    task.abort();
    assert_eq!(frame.hostname, "node-1");
    assert!(frame.errors.is_empty());
    (frame, body_text(&state, &health()).await)
}

/// The scope the server runs with decides which rows the loop collects
/// (issue #566).
#[tokio::test]
async fn the_loop_collects_the_configured_process_scope() {
    for (scope, others_expected) in [(ProcessScope::Gpu, false), (ProcessScope::All, true)] {
        let policy = ProcessPolicy {
            enabled: true,
            scope,
            command: CommandPolicy::Full,
        };
        let (frame, _) = first_tick(Box::new(OwnProcess), policy).await;
        let rows = frame.processes.as_ref().expect("process rows");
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

/// Without `processes` the loop does not even read the process list.
#[tokio::test]
async fn the_loop_reads_no_processes_when_they_are_off() {
    let policy = ProcessPolicy {
        enabled: false,
        scope: ProcessScope::All,
        command: CommandPolicy::Full,
    };
    struct MustNotList;
    impl GpuReader for MustNotList {
        fn get_gpu_info(&self) -> Vec<GpuInfo> {
            Vec::new()
        }
        fn get_process_info(&self) -> Vec<ProcessInfo> {
            panic!("the process list was read")
        }
    }
    // `first_tick` checks that no section failed.
    let (frame, body) = first_tick(Box::new(MustNotList), policy).await;
    assert!(frame.processes.is_none());
    assert!(!body.contains("all_smi_process_"), "{body}");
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
        let (frame, body) = first_tick(Box::new(OneProcess), policy).await;
        let rows = frame.processes.as_ref().expect("process rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].command, expected);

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
        processes: Default::default(),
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
        processes: Default::default(),
    });
    assert!(slot.set(Arc::downgrade(&readers)).is_ok());

    readers.gpu_readers_at(start + LateGpuReader::INITIAL_BACKOFF);
    assert_eq!(seen.load(Ordering::SeqCst), 1);
}

/// Over six ticks the loop's collector lists the processes that a full pass
/// lists, with the same metadata, although it reads the whole table on the
/// first and the sixth only (issue #577; `process_list::table` tests which).
#[cfg(unix)]
#[test]
fn the_process_rows_of_six_ticks_equal_a_full_pass() {
    use crate::device::process_list::collect_process_rows;

    struct Stop(Vec<std::process::Child>);
    impl Drop for Stop {
        fn drop(&mut self) {
            for child in &mut self.0 {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
    let children = Stop(
        (0..3)
            .map(|_| {
                crate::utils::command::new_command("sleep")
                    .arg("600")
                    .spawn()
                    .unwrap()
            })
            .collect(),
    );
    // Other processes on the host come and go while this runs.
    let mut pids: Vec<u32> = children.0.iter().map(std::process::Child::id).collect();
    pids.push(std::process::id());
    let identity = |rows: Vec<ProcessInfo>| -> Vec<_> {
        rows.into_iter()
            .filter(|row| pids.contains(&row.pid))
            .map(|row| {
                let ids = (row.pid, row.ppid, row.device_uuid, row.uses_gpu);
                (ids, row.process_name, row.command, row.user, row.start_time)
            })
            .collect()
    };

    let policy = ProcessPolicy {
        enabled: true,
        scope: ProcessScope::All,
        command: CommandPolicy::Full,
    };
    let readers = readers_with(Box::new(OwnProcess), policy);
    let full_readers: Vec<Box<dyn GpuReader>> = vec![Box::new(OwnProcess)];
    let expected = identity(collect_process_rows(&full_readers));
    assert_eq!(expected.len(), 4);
    for tick in 1..=6 {
        assert_eq!(identity(readers.collect_processes()), expected, "{tick}");
    }
}

/// `count` idle processes, stopped when dropped.
#[cfg(target_os = "linux")]
struct IdleProcesses(Vec<std::process::Child>);

#[cfg(target_os = "linux")]
impl IdleProcesses {
    fn spawn(count: usize) -> Self {
        let mut children = Self(Vec::new());
        for _ in 0..count {
            let child = crate::utils::command::new_command("sleep")
                .arg("300")
                .spawn();
            children.0.push(child.expect("sleep starts"));
        }
        children
    }
}

#[cfg(target_os = "linux")]
impl Drop for IdleProcesses {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
        }
        for child in &mut self.0 {
            let _ = child.wait();
        }
    }
}

/// The share of a tick spent collecting processes, for each scope, on a host
/// with at least 2000 processes, and the memory 16 frames retain (issue #577).
///
/// A tick is measured from the start of the collection to the published
/// frame. The sections run at the same time, so the process section's share
/// is its own wall time over that of the tick.
///
/// ```text
/// cargo test --lib bench_process_section_share -- --ignored --nocapture
/// ```
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "measurement: run with --ignored --nocapture"]
async fn bench_process_section_share() {
    /// Times the process section of the real readers.
    struct Timed {
        readers: CollectionReaders,
        processes: Mutex<Vec<Duration>>,
    }
    impl SnapshotCollector for Timed {
        fn hostname(&self) -> String {
            self.readers.hostname()
        }
        fn collect_gpus(&self) -> Vec<GpuInfo> {
            self.readers.collect_gpus()
        }
        fn collect_cpus(&self) -> Vec<CpuInfo> {
            self.readers.collect_cpus()
        }
        fn collect_memory(&self) -> Vec<MemoryInfo> {
            self.readers.collect_memory()
        }
        fn collect_chassis(&self) -> Vec<ChassisInfo> {
            self.readers.collect_chassis()
        }
        fn collect_processes(&self) -> Vec<ProcessInfo> {
            let started = Instant::now();
            let rows = self.readers.collect_processes();
            self.processes.lock().unwrap().push(started.elapsed());
            rows
        }
        fn collect_storage(&self) -> Vec<StorageInfo> {
            self.readers.collect_storage()
        }
    }
    fn cpu_ticks() -> u64 {
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
        let fields: Vec<&str> = stat.rsplit(')').next().unwrap().split(' ').collect();
        fields[12].parse::<u64>().unwrap() + fields[13].parse::<u64>().unwrap()
    }

    const TICKS: usize = 11;
    let _idle = IdleProcesses::spawn(2000);
    for scope in [ProcessScope::All, ProcessScope::Gpu] {
        let policy = ProcessPolicy {
            enabled: true,
            scope,
            command: CommandPolicy::Full,
        };
        let collector = Arc::new(Timed {
            readers: CollectionReaders::new(policy),
            processes: Mutex::new(Vec::new()),
        });
        let state = shared_state();
        let interval = Duration::from_secs(1);
        let bus = FrameBus::new(interval, policy);
        let includes = crate::cli::SnapshotIncludes {
            gpu: true,
            cpu: true,
            memory: true,
            chassis: true,
            process: true,
            storage: true,
        };
        let gate = crate::snapshot::SectionGate::with_caller_logging();
        let mut ticks = Vec::new();
        let mut rows = 0;
        let mut cpu = 0;
        for tick in 0..TICKS {
            tokio::time::sleep(interval).await;
            if tick == 1 {
                cpu = cpu_ticks();
            }
            let started = Instant::now();
            let snapshot = crate::snapshot::collect_once_gated(
                collector.clone(),
                &includes,
                Duration::from_secs(30),
                &gate,
            )
            .await;
            rows = snapshot.processes.as_ref().map_or(0, Vec::len);
            publish_tick(&state, &bus, &health(), started, snapshot).await;
            ticks.push(started.elapsed());
        }
        let cpu = cpu_ticks() - cpu;
        // The first tick reads names and command lines for the first time.
        let processes = collector.processes.lock().unwrap()[1..].to_vec();
        let mut shares: Vec<f64> = processes
            .iter()
            .zip(&ticks[1..])
            .map(|(p, t)| 100.0 * p.as_secs_f64() / t.as_secs_f64())
            .collect();
        let mean = |d: &[Duration]| d.iter().sum::<Duration>() / d.len() as u32;
        shares.sort_by(f64::total_cmp);
        println!(
            "scope {scope}: {rows} rows, tick mean {:?}, process section mean {:?} ({processes:?}), \
             median share {:.0}%, CPU {} ms per tick",
            mean(&ticks[1..]),
            mean(&processes),
            shares[shares.len() / 2],
            cpu as usize * 10 / (TICKS - 1)
        );

        // What `FRAME_BUFFER` keeps while an `/events` client is connected.
        let frame = bus.latest().await.unwrap();
        println!(
            "scope {scope}: 16 frames retain {:.1} MiB",
            16.0 * frame.snapshot.heap_bytes() as f64 / 1_048_576.0
        );
    }
}
