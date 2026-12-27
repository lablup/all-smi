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

//! Tests for the WAL flush cycle (issue #503): lifetime totals are only
//! collected when the file is due for compaction, and compaction keeps the
//! replayed totals exact.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::RwLock;

use super::{
    Cycle, LIFETIME_SNAPSHOTS, WAL_MAX_BYTES, WalSession, WalWriter, flush_cycle, replay_from_path,
};
use crate::app_state::AppState;
use crate::metrics::energy::{EnergyKey, PowerIntegrator};

type Shared = Arc<RwLock<AppState>>;

fn key() -> EnergyKey {
    EnergyKey::gpu("test-host", "uuid-flush")
}

/// Integrate `watts` for ten seconds on top of whatever the device has.
async fn add_ten_seconds(state: &Shared, origin: Instant, step: u32, watts: f64) {
    let mut s = state.write().await;
    let at = origin + Duration::from_secs(10) * step;
    s.energy.integrator_mut().record_sample(key(), at, watts);
}

fn replayed_total(path: &std::path::Path) -> f64 {
    let mut integ = PowerIntegrator::default();
    let index = replay_from_path(path, &mut integ).expect("replay");
    index
        .lookup(key().host_hash(), key().device_hash())
        .unwrap_or(0.0)
}

/// One flush cycle with a freshly opened writer, which is closed again:
/// on Windows it holds the file with `share_mode(0)`, so replaying while it
/// is open fails with a sharing violation.
async fn open_and_flush(path: &std::path::Path, state: &Shared) {
    let mut session = WalSession::new(None);
    session.writer = Some(WalWriter::open(path).unwrap());
    flush_cycle(&mut session, path, state, Cycle::Periodic).await;
    assert!(session.writer.is_some());
}

fn snapshots() -> usize {
    LIFETIME_SNAPSHOTS.with(|count| count.get())
}

#[tokio::test(flavor = "current_thread")]
async fn a_small_wal_never_collects_lifetime_totals() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let wal_path = dir.path().join("small.bin");
    let state: Shared = Arc::new(RwLock::new(AppState::new()));
    let origin = Instant::now();
    add_ten_seconds(&state, origin, 0, 100.0).await;
    add_ten_seconds(&state, origin, 1, 100.0).await;

    let before = snapshots();
    let mut session = WalSession::new(None);
    session.writer = Some(WalWriter::open(&wal_path).unwrap());
    flush_cycle(&mut session, &wal_path, &state, Cycle::Periodic).await;
    add_ten_seconds(&state, origin, 2, 100.0).await;
    flush_cycle(&mut session, &wal_path, &state, Cycle::Periodic).await;
    // Close the writer before replaying (see `open_and_flush`).
    drop(session);

    assert_eq!(
        snapshots() - before,
        0,
        "a WAL below the compaction threshold must not snapshot lifetime totals"
    );
    assert!((replayed_total(&wal_path) - 2_000.0).abs() < 1e-6);
}

#[tokio::test(flavor = "current_thread")]
async fn a_wal_above_the_threshold_snapshots_once_and_compacts_exactly() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let wal_path = dir.path().join("large.bin");
    // A sparse file just past the threshold. Its zeroed records carry no
    // energy, so the device total is what this test integrates.
    {
        let file = std::fs::File::create(&wal_path).unwrap();
        file.set_len(WAL_MAX_BYTES + 24).unwrap();
    }

    let state: Shared = Arc::new(RwLock::new(AppState::new()));
    let origin = Instant::now();
    add_ten_seconds(&state, origin, 0, 100.0).await;
    add_ten_seconds(&state, origin, 1, 100.0).await;

    let before = snapshots();
    open_and_flush(&wal_path, &state).await;
    assert_eq!(snapshots() - before, 1, "compaction takes one snapshot");

    let size = std::fs::metadata(&wal_path).unwrap().len();
    assert!(
        size < 1024,
        "compaction must rewrite the file to one record per device, got {size} bytes"
    );
    assert!((replayed_total(&wal_path) - 1_000.0).abs() < 1e-6);

    // The next cycle is back under the threshold: no further snapshot, and
    // the new delta lands once on top of the compacted record.
    add_ten_seconds(&state, origin, 2, 100.0).await;
    open_and_flush(&wal_path, &state).await;
    assert_eq!(snapshots() - before, 1);
    assert!((replayed_total(&wal_path) - 2_000.0).abs() < 1e-6);
}

/// Issue #549: a CPU that has had no power reading since the restart has not
/// claimed its replayed total. Compacting the file meanwhile must keep that
/// total, and must not count it twice once it is claimed.
#[tokio::test(flavor = "current_thread")]
async fn compaction_keeps_the_totals_nobody_has_claimed_yet() {
    let dir = crate::common::test_env::trusted_tempdir().unwrap();
    let wal_path = dir.path().join("unclaimed.bin");
    let cpu = EnergyKey::cpu("test-host");
    let mut writer = WalWriter::open(&wal_path).unwrap();
    writer
        .write_record(cpu.host_hash(), cpu.device_hash(), 5_000.0)
        .unwrap();
    drop(writer);

    let mut app = AppState::new();
    app.energy_wal_replay = replay_from_path(&wal_path, app.energy.integrator_mut()).unwrap();
    let state: Shared = Arc::new(RwLock::new(app));
    let cpu_total = || {
        let index = replay_from_path(&wal_path, &mut PowerIntegrator::default()).unwrap();
        index.lookup(cpu.host_hash(), cpu.device_hash())
    };
    // Zeroed records past the threshold carry no energy but make it compact.
    let compact = async || {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&wal_path)
            .unwrap();
        file.set_len(WAL_MAX_BYTES + 24).unwrap();
        drop(file);
        open_and_flush(&wal_path, &state).await;
        assert!(std::fs::metadata(&wal_path).unwrap().len() < 1024);
    };

    compact().await;
    assert_eq!(cpu_total(), Some(5_000.0));

    {
        let mut s = state.write().await;
        let app = &mut *s;
        app.energy_wal_replay
            .seed_if_matches(&cpu, app.energy.integrator_mut());
    }
    compact().await;
    assert_eq!(cpu_total(), Some(5_000.0));
}
