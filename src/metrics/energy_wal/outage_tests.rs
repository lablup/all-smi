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

//! Tests for a WAL that cannot be opened, renamed or replayed for a while
//! (issue #555): no energy is lost or counted twice, and compaction never
//! deletes records this process has not loaded.

use std::cell::RefCell;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use tokio::sync::RwLock;

use super::faults::{self, Fault};
use super::{
    Cycle, EVICTION_CLOCK_AHEAD, LATE_DELTAS, MAX_REPLAY_RECORDS, RECORD_LEN, WAL_MAX_BYTES,
    WalReplayIndex, WalSession, WalWriter, flush_cycle, replace_wal, replay_at_startup,
    replay_from_path, spawn_wal_flush_task,
};
use crate::app_state::AppState;
use crate::metrics::energy::{
    EVICT_PRESSURE, EnergyKey, IDLE_EVICT_AFTER, MAX_DEVICES, PowerIntegrator,
};

const TICK: Duration = Duration::from_millis(20);
/// Far above anything these tests wait for, so only a hang reaches it.
const PATIENCE: Duration = Duration::from_secs(30);

fn key() -> EnergyKey {
    EnergyKey::gpu("test-host", "uuid-outage")
}

/// A record from before this process started, or from another one.
fn earlier_key() -> EnergyKey {
    EnergyKey::gpu("test-host", "uuid-earlier")
}

/// An application state fed 100 W for ten seconds at a time. Every total is
/// a whole number of joules, so the tests compare them exactly.
#[derive(Clone)]
struct Meter {
    state: Arc<RwLock<AppState>>,
    origin: Instant,
}

impl Meter {
    async fn new(replay: WalReplayIndex) -> Self {
        let mut app = AppState::new();
        app.energy_wal_replay = replay;
        let origin = Instant::now();
        app.energy
            .integrator_mut()
            .record_sample(key(), origin, 100.0);
        Self {
            state: Arc::new(RwLock::new(app)),
            origin,
        }
    }

    /// Integrate 1000 J, `step` being 1 for the first call.
    async fn add_1000_joules(&self, step: u32) {
        let at = self.origin + Duration::from_secs(10) * step;
        let mut state = self.state.write().await;
        let added = state
            .energy
            .integrator_mut()
            .record_sample(key(), at, 100.0);
        assert_eq!(added, 1_000.0);
    }

    async fn integrated(&self) -> f64 {
        let state = self.state.read().await;
        state.energy.integrator().lifetime_joules(&key())
    }

    async fn flush(&self, session: &mut WalSession, path: &Path) {
        flush_cycle(session, path, &self.state, Cycle::Periodic).await;
    }
}

fn wal_in(dir: &tempfile::TempDir) -> PathBuf {
    dir.path().join("energy-wal.bin")
}

fn replayed(path: &Path, key: &EnergyKey) -> f64 {
    let index = replay_from_path(path, &mut PowerIntegrator::default()).expect("replay");
    index
        .lookup(key.host_hash(), key.device_hash())
        .unwrap_or(0.0)
}

fn append_earlier(path: &Path, joules: f64) {
    let key = earlier_key();
    let mut writer = WalWriter::open(path).unwrap();
    writer
        .write_record(key.host_hash(), key.device_hash(), joules)
        .unwrap();
    writer.flush_and_fsync().unwrap();
}

/// Extend the file past the compaction threshold with zeroed records, which
/// carry no energy.
fn make_compaction_due(path: &Path) {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .unwrap();
    // Whole records, so that opening the file does not have to pad it.
    let records = WAL_MAX_BYTES / RECORD_LEN as u64 + 1;
    file.set_len(records * RECORD_LEN as u64).unwrap();
}

fn len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

fn is_compacted(path: &Path) -> bool {
    len(path) < 1024
}

/// A session whose writer is open, like that of a running flush task.
fn open_session(path: &Path) -> WalSession {
    let mut session = WalSession::new(None);
    session.writer = Some(WalWriter::open(path).unwrap());
    session
}

async fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

thread_local! {
    /// What the current thread logged since [`Log::capture`].
    static LOGGED: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Log lines of the current thread.
///
/// The subscriber is global and only the buffer is per thread. A scoped one
/// (`set_default`) loses events when a test on another thread reaches the
/// same log call first: `tracing` then caches that nobody listens to it.
#[derive(Clone, Copy)]
struct Log;

impl Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        LOGGED.with_borrow_mut(|log| log.extend_from_slice(buf));
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    fn capture() -> Self {
        static INSTALL: Once = Once::new();
        INSTALL.call_once(|| {
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_max_level(tracing::Level::INFO)
                .with_writer(|| Log)
                .finish();
            tracing::subscriber::set_global_default(subscriber)
                .expect("no other test installs a global subscriber");
        });
        LOGGED.take();
        Self
    }

    /// Lines that contain every one of `parts`.
    fn count(self, parts: &[&str]) -> usize {
        let log = LOGGED.with_borrow(|log| String::from_utf8(log.clone()).unwrap());
        log.lines()
            .filter(|line| parts.iter().all(|part| line.contains(part)))
            .count()
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_flush_task_that_cannot_open_the_file_resumes_when_it_can() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let path = wal_in(&dir);
    faults::inject(&path, Fault::Open, 3);
    let meter = Meter::new(replay_at_startup(path.clone()).await).await;
    meter.add_1000_joules(1).await;

    let task = spawn_wal_flush_task(meter.state.clone(), path.clone(), TICK);
    // The initial open and two later cycles fail with energy pending.
    wait_until("the opens failed", || {
        faults::remaining(&path, Fault::Open) == 0
    })
    .await;
    meter.add_1000_joules(2).await;
    wait_until("the pending energy is written", || len(&path) > 0).await;
    meter.add_1000_joules(3).await;
    task.shutdown().await;

    assert_eq!(meter.integrated().await, 3_000.0);
    assert_eq!(replayed(&path, &key()), 3_000.0);
}

#[tokio::test(flavor = "current_thread")]
async fn a_flush_task_that_loses_its_writer_resumes_when_it_can() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let path = wal_in(&dir);
    make_compaction_due(&path);
    let meter = Meter::new(replay_at_startup(path.clone()).await).await;
    meter.add_1000_joules(1).await;

    // The initial open succeeds. The first cycle compacts and cannot reopen
    // the compacted file, and neither can the next two.
    faults::inject_after(&path, Fault::Open, 1, 3);
    let task = spawn_wal_flush_task(meter.state.clone(), path.clone(), TICK);
    wait_until("the opens failed", || {
        faults::remaining(&path, Fault::Open) == 0
    })
    .await;
    assert!(is_compacted(&path));
    let before = len(&path);
    meter.add_1000_joules(2).await;
    wait_until("the pending energy is written", || len(&path) > before).await;
    meter.add_1000_joules(3).await;
    task.shutdown().await;

    assert_eq!(meter.integrated().await, 3_000.0);
    assert_eq!(replayed(&path, &key()), 3_000.0);
}

#[tokio::test(flavor = "current_thread")]
async fn the_final_flush_reopens_a_file_that_was_not_available() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let path = wal_in(&dir);
    faults::inject(&path, Fault::Open, 1);
    let meter = Meter::new(WalReplayIndex::default()).await;
    meter.add_1000_joules(1).await;

    // No periodic cycle runs before the shutdown.
    let task = spawn_wal_flush_task(meter.state.clone(), path.clone(), Duration::from_secs(3600));
    wait_until("the initial open failed", || {
        faults::remaining(&path, Fault::Open) == 0
    })
    .await;
    task.shutdown().await;

    assert_eq!(replayed(&path, &key()), 1_000.0);
}

/// The same outage without injection, on a path that really cannot be
/// opened, checking each cycle.
#[tokio::test(flavor = "current_thread")]
async fn deltas_stay_pending_while_there_is_no_writer() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let parent = dir.path().join("cache");
    let path = parent.join("energy-wal.bin");
    std::fs::write(&parent, b"a file where the directory belongs").unwrap();
    let log = Log::capture();
    let shown = path.display().to_string();

    let meter = Meter::new(WalReplayIndex::default()).await;
    let mut session = WalSession::new(None);
    for step in 1..=3 {
        meter.add_1000_joules(step).await;
        meter.flush(&mut session, &path).await;
        assert!(session.writer.is_none());
    }
    assert_eq!(
        log.count(&["WARN", &shown, "retrying on every flush"]),
        1,
        "an outage is logged once, not on every cycle"
    );

    std::fs::remove_file(&parent).unwrap();
    meter.flush(&mut session, &path).await;
    assert_eq!(log.count(&["INFO", &shown, "available again"]), 1);
    drop(session);
    assert_eq!(replayed(&path, &key()), 3_000.0);
}

#[tokio::test(flavor = "current_thread")]
async fn a_failure_at_the_final_flush_is_logged_as_not_retried() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let path = wal_in(&dir);
    faults::inject(&path, Fault::Open, 2);
    let log = Log::capture();
    let meter = Meter::new(WalReplayIndex::default()).await;
    let mut session = WalSession::new(None);

    meter.flush(&mut session, &path).await;
    flush_cycle(&mut session, &path, &meter.state, Cycle::Final).await;

    let shown = path.display().to_string();
    let failure = "injected Open failure";
    assert_eq!(log.count(&[&shown, failure, "retrying on every flush"]), 1);
    assert_eq!(log.count(&[&shown, failure, "not retried"]), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn a_failed_rename_keeps_the_old_file_and_every_delta() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let path = wal_in(&dir);
    append_earlier(&path, 500.0);
    make_compaction_due(&path);
    let replay = replay_at_startup(path.clone()).await;
    let meter = Meter::new(replay).await;
    let mut session = open_session(&path);

    faults::inject(&path, Fault::Rename, 1);
    meter.add_1000_joules(1).await;
    meter.flush(&mut session, &path).await;
    assert!(session.writer.is_some(), "the old file is open again");
    assert!(!is_compacted(&path));

    // The next cycle compacts.
    meter.add_1000_joules(2).await;
    meter.flush(&mut session, &path).await;
    drop(session);
    assert!(is_compacted(&path));
    assert_eq!(replayed(&path, &key()), 2_000.0);
    assert_eq!(replayed(&path, &earlier_key()), 500.0);
}

/// A sample that arrives between the cycle's first drain and the compaction
/// snapshot is drained with the snapshot. If the compaction fails before the
/// rename, that delta is in neither file and must still be written. After the
/// rename it is in the compacted file and must not be written again.
#[tokio::test(flavor = "current_thread")]
async fn late_deltas_are_written_exactly_once() {
    for (failed_renames, failed_reopens) in [(1, 0), (1, 1), (0, 0), (0, 1)] {
        let case = format!("{failed_renames} failed renames, {failed_reopens} failed reopens");
        let dir = crate::common::test_env::trusted_tempdir().unwrap();
        let path = wal_in(&dir);
        make_compaction_due(&path);
        let meter = Meter::new(WalReplayIndex::default()).await;
        let mut session = open_session(&path);
        meter.add_1000_joules(1).await;

        // Queue the sample behind the cycle's first drain: this reader keeps
        // the drain waiting, the sample's writer waits next in line, and the
        // snapshot of the compaction comes after both. With one thread, a
        // yield runs each new task up to the lock.
        let gate = meter.state.clone().read_owned().await;
        faults::inject(&path, Fault::Rename, failed_renames);
        faults::inject(&path, Fault::Open, failed_reopens);
        let late_before = LATE_DELTAS.get();
        let cycle = {
            let (meter, path) = (meter.clone(), path.clone());
            tokio::spawn(async move {
                meter.flush(&mut session, &path).await;
                session
            })
        };
        tokio::task::yield_now().await;
        let late = {
            let meter = meter.clone();
            tokio::spawn(async move { meter.add_1000_joules(2).await })
        };
        tokio::task::yield_now().await;
        drop(gate);
        late.await.unwrap();
        let mut session = cycle.await.unwrap();
        assert_eq!(LATE_DELTAS.get() - late_before, 1, "{case}");
        assert_eq!(faults::remaining(&path, Fault::Rename), 0, "{case}");
        assert_eq!(faults::remaining(&path, Fault::Open), 0, "{case}");
        assert_eq!(session.writer.is_some(), failed_reopens == 0, "{case}");
        assert_eq!(is_compacted(&path), failed_renames == 0, "{case}");

        if (failed_renames, failed_reopens) == (1, 1) {
            // Compacting again would write the totals and hide a lost delta,
            // so let the next cycle only append.
            session.foreign_records = true;
        } else {
            // Already on disk, without another cycle.
            session.writer = None;
            assert_eq!(replayed(&path, &key()), 2_000.0, "{case}");
            session = open_session(&path);
            session.foreign_records = true;
        }
        meter.flush(&mut session, &path).await;
        drop(session);
        assert_eq!(replayed(&path, &key()), 2_000.0, "{case}");
    }
}

/// A directory in place of the temporary file fails the compaction before
/// the old writer is closed.
#[tokio::test(flavor = "current_thread")]
async fn a_compaction_that_cannot_write_its_file_keeps_the_writer() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let path = wal_in(&dir);
    make_compaction_due(&path);
    std::fs::create_dir(dir.path().join("energy-wal.bin.tmp")).unwrap();
    let meter = Meter::new(WalReplayIndex::default()).await;
    let mut session = open_session(&path);
    // Any attempt to reopen the WAL would use this up.
    faults::inject(&path, Fault::Open, 1);

    for step in 1..=2 {
        meter.add_1000_joules(step).await;
        meter.flush(&mut session, &path).await;
        assert!(session.writer.is_some());
    }
    assert_eq!(faults::remaining(&path, Fault::Open), 1);
    drop(session);
    assert!(!is_compacted(&path));
    assert_eq!(replayed(&path, &key()), 2_000.0);
}

#[tokio::test(flavor = "current_thread")]
async fn a_failed_reopen_after_the_rename_counts_nothing_twice() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let path = wal_in(&dir);
    make_compaction_due(&path);
    let meter = Meter::new(WalReplayIndex::default()).await;
    let mut session = open_session(&path);

    faults::inject(&path, Fault::Open, 2);
    meter.add_1000_joules(1).await;
    meter.flush(&mut session, &path).await;
    assert!(session.writer.is_none());
    assert!(is_compacted(&path));
    assert_eq!(replayed(&path, &key()), 1_000.0);

    meter.add_1000_joules(2).await;
    meter.flush(&mut session, &path).await;
    assert!(session.writer.is_none());
    meter.flush(&mut session, &path).await;
    assert!(session.writer.is_some());
    assert!(!session.foreign_records, "nobody else changed the file");
    drop(session);
    assert_eq!(replayed(&path, &key()), 2_000.0);
}

#[tokio::test(flavor = "current_thread")]
async fn compaction_after_a_failed_replay_keeps_the_earlier_totals() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let path = wal_in(&dir);
    append_earlier(&path, 5_000.0);
    make_compaction_due(&path);

    // Move the file away and put a directory in its place, so the replay
    // fails for real.
    let aside = dir.path().join("aside.bin");
    std::fs::rename(&path, &aside).unwrap();
    std::fs::create_dir(&path).unwrap();
    let log = Log::capture();
    let replay = replay_at_startup(path.clone()).await;
    let shown = path.display().to_string();
    assert_eq!(
        log.count(&["WARN", &shown, "failed", "not retried until the next start"]),
        1
    );
    std::fs::remove_dir(&path).unwrap();
    std::fs::rename(&aside, &path).unwrap();

    let meter = Meter::new(replay).await;
    let mut session = WalSession::new(None);
    for step in 1..=2 {
        meter.add_1000_joules(step).await;
        meter.flush(&mut session, &path).await;
    }
    drop(session);
    assert_eq!(replayed(&path, &earlier_key()), 5_000.0);
    assert_eq!(replayed(&path, &key()), 2_000.0);
    assert_eq!(log.count(&["due for compaction"]), 1);
}

/// Another all-smi can use the file while this one has no writer. Its
/// records are not in this process's totals, so a compaction would delete
/// them.
#[tokio::test(flavor = "current_thread")]
async fn records_another_process_added_during_an_outage_are_not_compacted_away() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let path = wal_in(&dir);
    let meter = Meter::new(replay_at_startup(path.clone()).await).await;
    let replayed_len = meter.state.read().await.energy_wal_replay.known_len();
    assert_eq!(replayed_len, Some(0));
    let mut session = WalSession::new(replayed_len);

    faults::inject(&path, Fault::Open, 1);
    meter.add_1000_joules(1).await;
    meter.flush(&mut session, &path).await;
    assert!(session.writer.is_none());

    append_earlier(&path, 700.0);
    make_compaction_due(&path);
    for step in 2..=3 {
        meter.add_1000_joules(step).await;
        meter.flush(&mut session, &path).await;
    }
    drop(session);
    assert_eq!(replayed(&path, &earlier_key()), 700.0);
    assert_eq!(replayed(&path, &key()), 3_000.0);
}

/// The same after a compaction whose reopen failed: this process then knows
/// the length of the compacted file.
#[tokio::test(flavor = "current_thread")]
async fn records_added_after_a_compaction_without_a_reopen_are_kept() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let path = wal_in(&dir);
    make_compaction_due(&path);
    let meter = Meter::new(WalReplayIndex::default()).await;
    let mut session = open_session(&path);
    faults::inject(&path, Fault::Open, 1);
    meter.add_1000_joules(1).await;
    meter.flush(&mut session, &path).await;
    assert!(session.writer.is_none());
    assert!(is_compacted(&path));

    append_earlier(&path, 700.0);
    make_compaction_due(&path);
    meter.add_1000_joules(2).await;
    meter.flush(&mut session, &path).await;
    drop(session);
    assert_eq!(replayed(&path, &earlier_key()), 700.0);
    assert_eq!(replayed(&path, &key()), 2_000.0);
}

/// Records added between the startup replay and the first open are not in
/// the totals either.
#[tokio::test(flavor = "current_thread")]
async fn the_flush_task_checks_the_file_against_what_was_replayed() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let path = wal_in(&dir);
    append_earlier(&path, 100.0);
    let meter = Meter::new(replay_at_startup(path.clone()).await).await;
    append_earlier(&path, 700.0);
    make_compaction_due(&path);
    run_flush_task_past_a_cycle(&meter, &path).await;
    assert_eq!(replayed(&path, &earlier_key()), 800.0);
    assert_eq!(replayed(&path, &key()), 1_000.0);
}

/// A library caller that never replayed the file, or kept the default index
/// after a failure, does not have its totals.
#[tokio::test(flavor = "current_thread")]
async fn a_file_that_was_never_replayed_is_not_compacted() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let path = wal_in(&dir);
    append_earlier(&path, 700.0);
    make_compaction_due(&path);
    let meter = Meter::new(WalReplayIndex::default()).await;
    run_flush_task_past_a_cycle(&meter, &path).await;
    assert_eq!(replayed(&path, &earlier_key()), 700.0);
    assert_eq!(replayed(&path, &key()), 1_000.0);
}

/// Run the flush task until a periodic cycle, which would compact, is over.
async fn run_flush_task_past_a_cycle(meter: &Meter, path: &Path) {
    meter.add_1000_joules(1).await;
    let task = spawn_wal_flush_task(meter.state.clone(), path.to_path_buf(), TICK);
    let before = len(path);
    wait_until("a cycle wrote", || len(path) != before).await;
    task.shutdown().await;
}

/// A large file is read to the end. Records left out would be missing from
/// the totals and deleted by the first compaction.
#[tokio::test(flavor = "current_thread")]
async fn records_past_the_size_warning_are_counted_and_survive_a_flush() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let path = wal_in(&dir);
    let file = std::fs::File::create(&path).unwrap();
    file.set_len((MAX_REPLAY_RECORDS * RECORD_LEN) as u64)
        .unwrap();
    drop(file);
    append_earlier(&path, 700.0);

    let log = Log::capture();
    let replay = replay_from_path(&path, &mut PowerIntegrator::default()).unwrap();
    let shown = path.display().to_string();
    assert_eq!(log.count(&["WARN", &shown, "startup takes longer"]), 1);
    let mut session = WalSession::new(replay.known_len());
    let meter = Meter::new(replay).await;
    meter.add_1000_joules(1).await;
    meter.flush(&mut session, &path).await;
    drop(session);
    assert!(is_compacted(&path));
    assert_eq!(replayed(&path, &earlier_key()), 700.0);
    assert_eq!(replayed(&path, &key()), 1_000.0);
}

#[tokio::test(flavor = "current_thread")]
async fn deltas_the_writer_refuses_are_written_later() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let path = wal_in(&dir);
    let log = Log::capture();
    let meter = Meter::new(WalReplayIndex::default()).await;
    let mut session = open_session(&path);
    // A second device with a pending delta. One of the two records gets
    // through before the failure.
    {
        let mut state = meter.state.write().await;
        let integrator = state.energy.integrator_mut();
        for step in 0..=1 {
            let at = meter.origin + Duration::from_secs(10) * step;
            integrator.record_sample(earlier_key(), at, 50.0);
        }
    }
    meter.add_1000_joules(1).await;
    faults::inject_after(&path, Fault::Write, 1, 2);
    meter.flush(&mut session, &path).await;
    assert_eq!(len(&path), RECORD_LEN as u64);
    meter.flush(&mut session, &path).await;
    assert_eq!(len(&path), RECORD_LEN as u64);
    meter.flush(&mut session, &path).await;
    drop(session);

    assert_eq!(replayed(&path, &key()), 1_000.0);
    assert_eq!(replayed(&path, &earlier_key()), 500.0);
    let shown = path.display().to_string();
    let written = |outcome| log.count(&[&shown, "writing to", outcome]);
    assert_eq!(written("retrying on every flush"), 1, "logged once");
    assert_eq!(written("works again"), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn repeated_compaction_failures_are_logged_once() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let path = wal_in(&dir);
    make_compaction_due(&path);
    faults::inject(&path, Fault::Rename, 2);
    let log = Log::capture();
    let meter = Meter::new(WalReplayIndex::default()).await;
    let mut session = open_session(&path);
    for step in 1..=3 {
        meter.add_1000_joules(step).await;
        meter.flush(&mut session, &path).await;
    }
    assert!(is_compacted(&path));
    let shown = path.display().to_string();
    let compacted = |outcome| log.count(&[&shown, "compacting", outcome]);
    assert_eq!(compacted("retrying on every flush"), 1);
    assert_eq!(compacted("works again"), 1);
}

/// After a failed sync, records can still be in the old writer's buffer when
/// the compaction starts. They have to be written before the file's length
/// is taken, or the file looks changed by someone else.
#[tokio::test(flavor = "current_thread")]
async fn a_compaction_writes_out_the_old_buffer_first() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let path = wal_in(&dir);
    make_compaction_due(&path);
    let meter = Meter::new(WalReplayIndex::default()).await;
    let mut session = open_session(&path);
    faults::inject(&path, Fault::Sync, 1);
    meter.add_1000_joules(1).await;
    meter.flush(&mut session, &path).await;
    assert_eq!(faults::remaining(&path, Fault::Sync), 0);
    assert!(is_compacted(&path));
    assert!(!session.foreign_records);
    drop(session);
    assert_eq!(replayed(&path, &key()), 1_000.0);
}

#[tokio::test(flavor = "current_thread")]
async fn a_panic_in_the_blocking_task_does_not_end_persistence() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let path = wal_in(&dir);
    let meter = Meter::new(WalReplayIndex::default()).await;
    let mut session = open_session(&path);
    faults::inject(&path, Fault::Panic, 1);
    meter.add_1000_joules(1).await;
    meter.flush(&mut session, &path).await;
    assert_eq!(faults::remaining(&path, Fault::Panic), 0);
    assert!(session.writer.is_some(), "reopened in the same cycle");
    assert!(!session.foreign_records);

    meter.add_1000_joules(2).await;
    meter.flush(&mut session, &path).await;
    drop(session);
    assert_eq!(replayed(&path, &key()), 2_000.0);
}

/// The next start compacts instead, so that shutdown stays short.
#[tokio::test(flavor = "current_thread")]
async fn the_final_flush_does_not_compact() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let path = wal_in(&dir);
    make_compaction_due(&path);
    let meter = Meter::new(WalReplayIndex::default()).await;
    let mut session = open_session(&path);
    meter.add_1000_joules(1).await;
    flush_cycle(&mut session, &path, &meter.state, Cycle::Final).await;
    drop(session);
    assert!(!is_compacted(&path));
    assert_eq!(replayed(&path, &key()), 1_000.0);
}

/// The WAL is closed while the rename waits, so another all-smi can append
/// to it then.
#[test]
fn a_file_that_changed_during_compaction_is_not_replaced() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let path = wal_in(&dir);
    let compacted = dir.path().join("compacted");
    std::fs::write(&compacted, b"").unwrap();
    append_earlier(&path, 700.0);

    assert!(replace_wal(&compacted, &path, 0).is_err());
    assert_eq!(replayed(&path, &earlier_key()), 700.0);
    replace_wal(&compacted, &path, RECORD_LEN as u64).unwrap();
    assert_eq!(replayed(&path, &earlier_key()), 0.0);
}

/// Records appended after a torn one used to land off their boundaries, and
/// the next replay read garbage instead of them.
#[test]
fn records_appended_after_a_torn_one_are_replayed() {
    for torn in 1..RECORD_LEN as u64 {
        let dir = crate::common::test_env::trusted_tempdir().unwrap();
        let path = wal_in(&dir);
        append_earlier(&path, 100.0);
        append_earlier(&path, 200.0);
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(RECORD_LEN as u64 + torn).unwrap();
        drop(file);

        append_earlier(&path, 300.0);
        assert_eq!(len(&path), 3 * RECORD_LEN as u64);
        assert_eq!(replayed(&path, &earlier_key()), 400.0, "torn at {torn}");
    }
}

/// Opening a FIFO normally waits for the other end, which would hang the
/// startup.
#[cfg(unix)]
#[test]
fn a_fifo_is_refused_without_waiting() {
    use std::os::unix::ffi::OsStrExt;

    use super::{open_secure_append, open_secure_read};

    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let path = wal_in(&dir);
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: `c_path` is a valid NUL-terminated string for the whole call.
    assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);

    let (done, result) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let read = open_secure_read(&path).unwrap_err().kind();
        let append = open_secure_append(&path, false).unwrap_err().kind();
        let replay = replay_from_path(&path, &mut PowerIntegrator::default());
        let _ = done.send([read, append, replay.unwrap_err().kind()]);
    });
    let kinds = result.recv_timeout(PATIENCE).expect("no open waits");
    assert_eq!(kinds, [std::io::ErrorKind::InvalidInput; 3]);
}

/// Neither a leftover nor a planted temporary file ends up in the WAL.
#[tokio::test(flavor = "current_thread")]
async fn a_compaction_starts_from_an_empty_temporary_file() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let path = wal_in(&dir);
    make_compaction_due(&path);
    append_earlier(&dir.path().join("energy-wal.bin.tmp"), 9_000.0);
    let meter = Meter::new(WalReplayIndex::default()).await;
    let mut session = open_session(&path);
    meter.add_1000_joules(1).await;
    meter.flush(&mut session, &path).await;
    drop(session);
    assert!(is_compacted(&path));
    assert_eq!(replayed(&path, &earlier_key()), 0.0);
    assert_eq!(replayed(&path, &key()), 1_000.0);

    let existing = dir.path().join("existing");
    std::fs::write(&existing, b"").unwrap();
    assert!(WalWriter::open_file(&existing, true).is_err());
}

/// Real sharing violations, which only Windows has.
#[cfg(windows)]
mod held_file {
    use std::fs::{File, OpenOptions};
    use std::os::windows::fs::OpenOptionsExt;
    use std::thread::JoinHandle;

    use super::super::retry::{FileOp, RETRY_BUDGET, is_busy_code, while_busy};
    use super::*;

    const HOLD: Duration = Duration::from_millis(200);
    const SHARING_VIOLATION: i32 = 32;
    /// Other processes may read and write, but not rename or delete.
    const SHARE_READ_WRITE: u32 = 0x1 | 0x2;

    fn hold(path: &Path, share_mode: u32) -> File {
        // Something else may be holding the new file right now, which is
        // what issue #555 is about.
        while_busy(FileOp::Open, || {
            OpenOptions::new()
                .read(true)
                .share_mode(share_mode)
                .open(path)
        })
        .unwrap()
    }

    /// Hold `path` from another thread for [`HOLD`]. The handle is open when
    /// this returns.
    fn hold_for_a_moment(path: &Path) -> JoinHandle<()> {
        let file = hold(path, 0);
        std::thread::spawn(move || {
            std::thread::sleep(HOLD);
            drop(file);
        })
    }

    #[test]
    fn open_and_replay_wait_for_a_briefly_held_file() {
        let dir = crate::common::test_env::trusted_tempdir().unwrap();
        let path = wal_in(&dir);
        append_earlier(&path, 100.0);

        let holder = hold_for_a_moment(&path);
        let writer = WalWriter::open(&path).expect("open waits for the holder");
        drop(writer);
        holder.join().unwrap();

        let holder = hold_for_a_moment(&path);
        assert_eq!(replayed(&path, &earlier_key()), 100.0);
        holder.join().unwrap();
    }

    #[test]
    fn a_file_that_stays_held_returns_the_error_in_bounded_time() {
        let dir = crate::common::test_env::trusted_tempdir().unwrap();
        let path = wal_in(&dir);
        append_earlier(&path, 100.0);
        let _held = hold(&path, 0);

        let started = Instant::now();
        let open = WalWriter::open(&path).unwrap_err();
        let replay = replay_from_path(&path, &mut PowerIntegrator::default()).unwrap_err();
        let elapsed = started.elapsed();
        assert_eq!(open.raw_os_error(), Some(SHARING_VIOLATION));
        assert_eq!(replay.raw_os_error(), Some(SHARING_VIOLATION));
        assert!(elapsed >= 2 * RETRY_BUDGET, "gave up after {elapsed:?}");
        assert!(elapsed < 10 * RETRY_BUDGET, "took {elapsed:?}");
    }

    /// Records which codes a rename reports, because [`is_busy_code`] relies
    /// on them.
    #[test]
    fn a_rename_reports_a_held_file_with_a_code_that_is_retried() {
        for share_mode in [0, SHARE_READ_WRITE] {
            for hold_target in [true, false] {
                let dir = crate::common::test_env::trusted_tempdir().unwrap();
                let (from, to) = (dir.path().join("from"), dir.path().join("to"));
                std::fs::write(&from, b"new").unwrap();
                std::fs::write(&to, b"old").unwrap();
                let _held = hold(if hold_target { &to } else { &from }, share_mode);

                let code = std::fs::rename(&from, &to).unwrap_err().raw_os_error();
                println!("share_mode {share_mode}, target held: {hold_target}: {code:?}");
                assert!(code.is_some_and(|code| is_busy_code(FileOp::Rename, code)));
            }
        }
    }

    #[test]
    fn the_compaction_rename_waits_for_a_briefly_held_file() {
        for hold_target in [true, false] {
            let dir = crate::common::test_env::trusted_tempdir().unwrap();
            let path = wal_in(&dir);
            let compacted = dir.path().join("compacted");
            append_earlier(&path, 100.0);
            append_earlier(&compacted, 200.0);

            let holder = hold_for_a_moment(if hold_target { &path } else { &compacted });
            replace_wal(&compacted, &path, RECORD_LEN as u64).unwrap();
            holder.join().unwrap();
            assert_eq!(replayed(&path, &earlier_key()), 200.0);
        }
    }

    /// Startup, the flush task and shutdown against a file held past every
    /// retry, then released.
    #[tokio::test(flavor = "current_thread")]
    async fn the_flush_task_resumes_after_a_long_hold() {
        let dir = crate::common::test_env::trusted_tempdir().unwrap();
        let path = wal_in(&dir);
        append_earlier(&path, 5_000.0);
        let held = hold(&path, 0);
        let log = Log::capture();
        let shown = path.display().to_string();

        let meter = Meter::new(replay_at_startup(path.clone()).await).await;
        assert_eq!(log.count(&[&shown, "os error 32", "not retried until"]), 1);
        meter.add_1000_joules(1).await;
        let task = spawn_wal_flush_task(meter.state.clone(), path.clone(), TICK);
        wait_until("the initial open failed", || {
            log.count(&[&shown, "os error 32", "retrying on every flush"]) == 1
        })
        .await;
        drop(held);
        wait_until("the pending energy is written", || {
            len(&path) > RECORD_LEN as u64
        })
        .await;
        meter.add_1000_joules(2).await;
        task.shutdown().await;

        assert_eq!(replayed(&path, &key()), 2_000.0);
        assert_eq!(replayed(&path, &earlier_key()), 5_000.0);
    }
}

/// Move the eviction clock ahead, so that [`key`] is idle, and fill the
/// integrator up to the pressure threshold with devices that are not.
async fn make_the_device_idle_under_pressure(meter: &Meter) {
    EVICTION_CLOCK_AHEAD.set(IDLE_EVICT_AFTER * 2);
    let fresh = meter.origin + IDLE_EVICT_AFTER * 2;
    let mut state = meter.state.write().await;
    for i in 1..EVICT_PRESSURE {
        let filler = EnergyKey::gpu("test-host", format!("uuid-filler-{i}"));
        state
            .energy
            .integrator_mut()
            .record_sample(filler, fresh, 100.0);
    }
}

async fn is_tracked(meter: &Meter) -> bool {
    let state = meter.state.read().await;
    state.energy.integrator().has_samples(&key())
}

#[tokio::test(flavor = "current_thread")]
async fn an_evicted_device_keeps_its_total_across_compaction_and_return() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let path = wal_in(&dir);
    make_compaction_due(&path);
    let meter = Meter::new(replay_at_startup(path.clone()).await).await;
    meter.add_1000_joules(1).await;
    make_the_device_idle_under_pressure(&meter).await;
    let mut session = open_session(&path);

    meter.flush(&mut session, &path).await;
    // On Windows nobody else can read the file while the session has it.
    drop(session);
    assert!(!is_tracked(&meter).await, "the idle device is evicted");
    assert!(is_compacted(&path));
    assert_eq!(replayed(&path, &key()), 1_000.0);

    // A later compaction carries the total as well.
    make_compaction_due(&path);
    let mut session = open_session(&path);
    meter.flush(&mut session, &path).await;
    drop(session);
    assert!(is_compacted(&path));
    assert_eq!(replayed(&path, &key()), 1_000.0);

    // The device returns to this process, through the API mode feeder's
    // sequence, and continues from its total.
    {
        let mut state = meter.state.write().await;
        let state = &mut *state;
        let integrator = state.energy.integrator_mut();
        let back = meter.origin + IDLE_EVICT_AFTER * 3;
        state.energy_wal_replay.seed_if_matches(&key(), integrator);
        integrator.record_sample(key(), back, 100.0);
        assert_eq!(integrator.lifetime_joules(&key()), 1_000.0);
        integrator.record_sample(key(), back + Duration::from_secs(10), 100.0);
    }
    assert_eq!(meter.integrated().await, 2_000.0);
    let mut session = open_session(&path);
    meter.flush(&mut session, &path).await;
    drop(session);
    assert_eq!(replayed(&path, &key()), 2_000.0, "counted once");

    // A restarted process finds the same total.
    let mut restarted = PowerIntegrator::default();
    let mut index = replay_from_path(&path, &mut restarted).unwrap();
    assert_eq!(index.seed_if_matches(&key(), &mut restarted), 2_000.0);
}

/// A crash right after the eviction, before any compaction.
#[tokio::test(flavor = "current_thread")]
async fn an_evicted_total_is_in_the_file_before_the_next_compaction() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let path = wal_in(&dir);
    let meter = Meter::new(replay_at_startup(path.clone()).await).await;
    meter.add_1000_joules(1).await;
    make_the_device_idle_under_pressure(&meter).await;
    let mut session = open_session(&path);

    meter.flush(&mut session, &path).await;
    drop(session);
    assert!(!is_tracked(&meter).await);
    assert_eq!(replayed(&path, &key()), 1_000.0);
}

#[tokio::test(flavor = "current_thread")]
async fn a_failed_write_evicts_nothing() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let path = wal_in(&dir);
    let meter = Meter::new(WalReplayIndex::default()).await;
    let mut session = open_session(&path);
    meter.add_1000_joules(1).await;
    make_the_device_idle_under_pressure(&meter).await;

    for fault in [Fault::Write, Fault::Sync] {
        faults::inject(&path, fault, 1);
        meter.flush(&mut session, &path).await;
        assert_eq!(faults::remaining(&path, fault), 0);
        assert!(is_tracked(&meter).await, "{fault:?}");
    }

    meter.flush(&mut session, &path).await;
    drop(session);
    assert!(!is_tracked(&meter).await);
    assert_eq!(replayed(&path, &key()), 1_000.0);
}

#[test]
fn the_device_cap_is_logged_once_an_hour_at_most() {
    let log = Log::capture();
    let warning = ["WARN", "energy: tracking 10000 devices, the maximum"];
    let mut integ = PowerIntegrator::default();
    let origin = Instant::now();
    let fill = |integ: &mut PowerIntegrator, name: &str, at: Instant| {
        for i in 0..MAX_DEVICES + 100 {
            integ.record_sample(EnergyKey::gpu("host", format!("{name}-{i}")), at, 100.0);
        }
    };
    fill(&mut integ, "first", origin);
    assert_eq!(log.count(&warning), 1);

    // Room for a moment only: the warning is not repeated.
    let soon = origin + Duration::from_secs(1);
    integ.evict_idle(origin + IDLE_EVICT_AFTER, false, |_, _| true);
    fill(&mut integ, "churn", soon);
    assert_eq!(log.count(&warning), 1);

    let later = soon + IDLE_EVICT_AFTER;
    integ.evict_idle(later, false, |_, _| true);
    fill(&mut integ, "second", later);
    assert_eq!(log.count(&warning), 2, "a new episode is logged again");
}

/// Two servers on one WAL: the second starts from the recorded totals and
/// does not write.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn a_second_server_replays_the_wal_but_does_not_persist() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let path = wal_in(&dir);
    append_earlier(&path, 500.0);
    let log = Log::capture();
    let recorded = |startup: &super::WalStartup| {
        let key = earlier_key();
        startup.replay.lookup(key.host_hash(), key.device_hash())
    };

    let first = super::start(&path, Duration::ZERO).await;
    assert!(first.persist);
    assert_eq!(recorded(&first), Some(500.0));

    let second = super::start(&path, Duration::ZERO).await;
    assert!(!second.persist);
    assert_eq!(recorded(&second), Some(500.0));
    let shown = path.display().to_string();
    assert_eq!(log.count(&["WARN", "another all-smi is using", &shown]), 1);

    // A server that starts while its predecessor shuts down waits for it,
    // and then sees what that one wrote last.
    let shutdown = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        append_earlier(&path, 70.0);
        drop(first);
    };
    let (successor, ()) = tokio::join!(super::start(&path, PATIENCE), shutdown);
    assert!(successor.persist);
    assert_eq!(recorded(&successor), Some(570.0));
}

/// A directory that may not be used costs one warning with the way out, and
/// leaves the recorded totals alone.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn a_refused_directory_is_reported_once_and_not_used() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let target = dir.path().join("elsewhere");
    let link = dir.path().join("link");
    std::fs::create_dir(&target).unwrap();
    append_earlier(&target.join("energy-wal.bin"), 500.0);
    let before = std::fs::read(target.join("energy-wal.bin")).unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let log = Log::capture();

    let startup = super::start(&link.join("energy-wal.bin"), PATIENCE).await;

    assert!(!startup.persist && startup.lock.is_none());
    assert!(startup.replay.is_empty());
    assert_eq!(log.count(&["WARN"]), 1);
    assert_eq!(
        log.count(&["not using", "the directory that the link points to"]),
        1
    );
    let names: Vec<_> = std::fs::read_dir(&target).unwrap().collect();
    assert_eq!(names.len(), 1, "nothing is created there: {names:?}");
    assert_eq!(
        std::fs::read(target.join("energy-wal.bin")).unwrap(),
        before
    );
}

/// More totals than the replay index holds: the ones it had to skip are not
/// deleted from the file by a compaction.
#[tokio::test(flavor = "current_thread")]
async fn a_file_with_too_many_devices_is_not_compacted() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let path = wal_in(&dir);
    let mut writer = WalWriter::open(&path).unwrap();
    for i in 1..=MAX_DEVICES as u64 {
        writer.write_record(i, i, 1.0).unwrap();
    }
    writer.flush_and_fsync().unwrap();
    drop(writer);
    append_earlier(&path, 500.0);
    make_compaction_due(&path);

    let log = Log::capture();
    // Not `replay_at_startup`, which logs on another thread.
    let replay = replay_from_path(&path, &mut PowerIntegrator::default()).unwrap();
    assert_eq!(replay.len(), MAX_DEVICES);
    assert_eq!(log.count(&["WARN", "totals of more than 10000 devices"]), 1);
    let meter = Meter::new(replay).await;
    let mut session = open_session(&path);
    meter.add_1000_joules(1).await;
    meter.flush(&mut session, &path).await;
    drop(session);

    assert!(len(&path) > WAL_MAX_BYTES);
    assert_eq!(log.count(&["WARN", "also after a restart"]), 1);
    let earlier = earlier_key().device_hash().to_le_bytes();
    let bytes = std::fs::read(&path).unwrap();
    assert!(
        bytes
            .as_chunks::<RECORD_LEN>()
            .0
            .iter()
            .any(|record| record[8..16] == earlier)
    );
}
