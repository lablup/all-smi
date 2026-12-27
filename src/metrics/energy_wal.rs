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

//! Append-only WAL for the energy accountant (issue #191).
//!
//! Each record persists the Joule delta accumulated for a single
//! `(host, device)` pair since the last flush. On startup the WAL is
//! replayed to seed the process-wide Prometheus counter so
//! `all_smi_energy_consumed_joules_total` stays monotonic across
//! restarts.
//!
//! # Record format
//!
//! Every record is 24 bytes, little-endian:
//!
//! | offset | field          | type |
//! |--------|----------------|------|
//! | 0      | `host_hash`    | u64  |
//! | 8      | `device_hash`  | u64  |
//! | 16     | `joules_delta` | f64  |
//!
//! The issue body specifies "16-byte record" but lists three 8-byte
//! fields; the actual record width is therefore 24 bytes. The narrower
//! number was a typo.
//!
//! This headerless layout is format v1. `host_hash` and `device_hash` are
//! `EnergyKey::host_hash` and `EnergyKey::device_hash`, a hash pinned in
//! `metrics::stable_hash` to the values every earlier release wrote, so files
//! move between versions in both directions without a migration. A future
//! format can announce itself in a leading record whose `joules_delta` is
//! `0.0`, which v1 readers skip.
//!
//! # Crash safety
//!
//! Records are independent. A partial tail (program or power killed
//! mid-write) is detected at replay time by the length check and
//! silently dropped — no record ever overrides the value of another.
//! The writer completes such a tail with zeros before it appends, so the
//! records after it stay on their 24-byte boundaries. It `fsync`s after
//! each flush batch.
//!
//! # Path hardening
//!
//! The WAL file lives in the platform cache directory (issue #229) —
//! by default `<cache>/all-smi/energy-wal.bin` resolved via
//! [`crate::common::paths::cache_dir`]: on Linux this is
//! `$XDG_CACHE_HOME/all-smi/energy-wal.bin` (or
//! `~/.cache/all-smi/energy-wal.bin` when `$XDG_CACHE_HOME` is unset),
//! on macOS `~/Library/Caches/all-smi/energy-wal.bin`, on Windows
//! `%LOCALAPPDATA%\all-smi\energy-wal.bin`. On Unix it is opened with
//! `O_NOFOLLOW` and `0o600`, matching the hardening applied by
//! `src/snapshot/mod.rs` and `src/record/writer.rs` (issue #185). On
//! Windows we use `share_mode(0)`.
//!
//! The directory must not be a symbolic link. When all-smi runs as root, no
//! other user may be able to write to it or to a directory above it
//! ([`crate::common::secure_write::ensure_trusted_dir`]). Otherwise the WAL
//! is not used and the counters stay in memory.
//!
//! # When the file is not available
//!
//! `share_mode(0)` makes an open fail while any other process has the file
//! open, so opens and the compaction rename wait up to a second for it
//! (the `retry` submodule, issue #555). If the file still cannot be opened,
//! the flush task leaves the deltas pending in the integrator and tries
//! again on its next cycle. Compaction rewrites the file from this process's
//! totals alone, so it is off for the rest of the process once the file may
//! hold records those totals do not cover: the startup replay failed, was never
//! done, or found more devices than it can hold, or the file changed while
//! the task had no writer.
//!
//! # One writer
//!
//! Two running instances must not write one WAL: completing a torn tail can
//! misalign a record that the other is still writing. Windows prevents it
//! with `share_mode(0)`. On Unix the API server takes an advisory lock on
//! `<wal file name>.lock` first ([`acquire_wal_lock`]). An instance that does
//! not get it starts from the recorded totals and does not persist its own.
//! The lock is a separate file because compaction replaces the WAL by rename.
//! Where locks do not work, the length checks above still stop a compaction
//! that would delete another instance's records.
//!
//! # Evicted devices
//!
//! The integrator drops devices that have been idle for long once it tracks
//! very many ([`PowerIntegrator::evict_idle`]). While the WAL is written, the
//! flush task does this, right after a cycle that wrote everything, and moves
//! the totals to the [`WalReplayIndex`]. Compaction carries them from there,
//! and a device that returns claims its total again.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::energy::{EnergyKey, MAX_DEVICES, PowerIntegrator};

#[cfg(test)]
mod faults;
pub(crate) mod retry;

use retry::{FileOp, while_busy};

/// On-disk record width in bytes.
pub const RECORD_LEN: usize = 24;

/// Default flush cadence (60 s) as specified by the issue body.
pub const DEFAULT_FLUSH_INTERVAL: Duration = Duration::from_secs(60);

/// Number of records above which `replay_from_path` warns that startup
/// takes longer.
///
/// It is not a limit. Records that were skipped would be missing from the
/// totals, and the next compaction would delete them. Replay streams the
/// file into a map of at most [`MAX_DEVICES`] entries, so a large file costs
/// time but not memory. 1 000 000 records are about 24 MB; compaction keeps
/// the file below that unless it is off (module docs, "When the file is not
/// available").
pub const MAX_REPLAY_RECORDS: usize = 1_000_000;

/// Soft ceiling (16 MiB, about 700 000 records) at which
/// [`spawn_wal_flush_task`] triggers a compaction rewrite of the WAL file in
/// place of append-only growth. It keeps startup replay cheap on realistic
/// workloads while still forgiving a burst of high-cardinality activity
/// before the first compaction kicks in.
pub const WAL_MAX_BYTES: u64 = 16 * 1024 * 1024;

// Tilde expansion is shared through `crate::common::paths::expand_tilde`
// — the formerly-duplicated helper that lived here is now a pass-through
// import so every settings-consuming callsite uses the same
// implementation.
use crate::common::paths::{cache_dir, expand_tilde};
use crate::common::secure_write::{DirRefused, create_trusted_dir, ensure_trusted_dir};

/// Resolve the on-disk WAL path from the merged energy config.
///
/// `configured` is the operator-supplied override from
/// `energy.wal_path` (config file) or `ALL_SMI_ENERGY_WAL_PATH` (env).
/// When `None` the helper falls back to the platform cache directory
/// (via [`crate::common::paths::cache_dir`]) and appends
/// `energy-wal.bin`. When that also returns `None` (no home-like dir
/// available on bare CI shells / containers without `$HOME`) the helper
/// returns `None` so callers can downgrade to in-memory-only counters
/// instead of writing into the CWD.
///
/// Issue #229: this is the single resolver every WAL-consuming entry
/// point goes through so the layout stays consistent with the record
/// output and users-CSV consumers.
pub fn resolve_wal_path(configured: Option<&str>) -> Option<PathBuf> {
    if let Some(s) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(expand_tilde(Path::new(s)));
    }
    cache_dir().map(|d| d.join("energy-wal.bin"))
}

/// Replay the WAL at `path`, if it exists.
///
/// Returns a [`WalReplayIndex`] that maps each `(host_hash,
/// device_hash)` pair to the accumulated Joule total from the file.
/// The integrator is not touched directly — the caller uses
/// [`WalReplayIndex::seed_if_matches`] each time a new sample arrives
/// to migrate the replay value into the integrator under the correct
/// label set once the live labels are known.
///
/// A truncated final record (file size not a multiple of
/// [`RECORD_LEN`]) is silently dropped. Missing files are not errors —
/// the caller is expected to start from scratch.
///
/// The `_integrator` parameter is accepted and ignored for forward
/// compatibility with a future in-place seeding mode; passing the
/// live integrator today lets callers keep the API stable.
///
/// Blocks for up to a second on Windows while another process holds the
/// file. A caller that also runs [`spawn_wal_flush_task`] must keep
/// [`WalReplayIndex::unloaded`] when this fails, or compaction deletes the
/// records that were not read.
pub fn replay_from_path(
    path: &Path,
    _integrator: &mut PowerIntegrator,
) -> io::Result<WalReplayIndex> {
    let path = expand_tilde(path);
    let opened = in_trusted_dir(&path, ensure_trusted_dir)
        .and_then(|path| while_busy(FileOp::Open, || open_secure_read(&path)));
    let mut f = match opened {
        Ok(f) => BufReader::new(f),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(WalReplayIndex::loaded(0)),
        Err(e) => return Err(e),
    };
    let file_len = f.get_ref().metadata()?.len();
    let record_count = file_len / RECORD_LEN as u64;
    if record_count > MAX_REPLAY_RECORDS as u64 {
        tracing::warn!(
            "energy WAL: {} is large ({record_count} records), so startup takes longer",
            path.display()
        );
    }

    let mut index = WalReplayIndex::loaded(file_len);
    let mut buf = [0u8; RECORD_LEN];
    for _ in 0..record_count {
        if let Err(e) = f.read_exact(&mut buf) {
            // Short read right at EOF counts as a torn final record
            // and is dropped per the issue spec.
            if e.kind() == io::ErrorKind::UnexpectedEof {
                break;
            }
            return Err(e);
        }
        let host_hash = u64::from_le_bytes(buf[0..8].try_into().unwrap());
        let device_hash = u64::from_le_bytes(buf[8..16].try_into().unwrap());
        let joules = f64::from_le_bytes(buf[16..24].try_into().unwrap());
        if !joules.is_finite() || joules <= 0.0 {
            // Corrupted / non-positive payload — silently drop to stay
            // consistent with the "each record independent" contract.
            continue;
        }
        index.accumulate(host_hash, device_hash, joules);
    }
    if index.skipped_devices {
        tracing::warn!(
            "energy WAL: {} has the totals of more than {MAX_DEVICES} devices; the ones beyond \
             that are not loaded, and this process will not compact the file so that they stay \
             in it",
            path.display()
        );
    }

    Ok(index)
}

/// Replay the WAL for a starting server, off the async workers.
///
/// A failure is logged and does not stop the server. The returned index then
/// is [`WalReplayIndex::unloaded`], so the flush task keeps the records that
/// were not read.
#[cfg(feature = "cli")]
pub(crate) async fn replay_at_startup(wal_path: PathBuf) -> WalReplayIndex {
    let path_display = wal_path.display().to_string();
    let result = tokio::task::spawn_blocking(move || {
        replay_from_path(&wal_path, &mut PowerIntegrator::default())
    })
    .await
    .unwrap_or_else(|e| Err(io::Error::other(e)));
    match result {
        Ok(index) => {
            if !index.is_empty() {
                tracing::info!(
                    "energy WAL: replayed {} records from {path_display}",
                    index.len()
                );
            }
            index
        }
        Err(e) => {
            tracing::warn!(
                "energy WAL: replay from {path_display} failed: {e}; not retried until the next \
                 start. Lifetime counters start from zero, and this process will not compact the \
                 file so that the recorded totals stay in it"
            );
            WalReplayIndex::unloaded()
        }
    }
}

/// Exclusive advisory lock on `<wal file name>.lock`. Held until dropped;
/// the OS releases it when the process exits or crashes.
#[derive(Debug)]
pub struct WalLock {
    /// `None` where opening the WAL is exclusive already.
    _file: Option<File>,
}

/// Result of [`acquire_wal_lock`].
#[derive(Debug)]
pub enum WalLockOutcome {
    Held(WalLock),
    /// Another process, or another lock in this one, holds it.
    HeldByOther,
    /// The lock could not be attempted, for example on a filesystem without
    /// `flock`.
    Unavailable(io::Error),
}

/// Take the lock that makes this process the only writer of the WAL at
/// `wal_path`. Does not wait for another holder. The lock file is left in
/// place when the lock is released, because deleting it would let two
/// processes hold locks on different files of the same name.
#[cfg(unix)]
pub fn acquire_wal_lock(wal_path: &Path) -> WalLockOutcome {
    let try_lock = || -> Result<File, fs::TryLockError> {
        let path = sibling_path(&expand_tilde(wal_path), "lock");
        let path = in_trusted_dir(&path, create_trusted_dir).map_err(fs::TryLockError::Error)?;
        let file = open_secure_append(&path, false).map_err(fs::TryLockError::Error)?;
        file.try_lock()?;
        Ok(file)
    };
    match try_lock() {
        Ok(file) => WalLockOutcome::Held(WalLock { _file: Some(file) }),
        Err(fs::TryLockError::WouldBlock) => WalLockOutcome::HeldByOther,
        Err(fs::TryLockError::Error(e)) => WalLockOutcome::Unavailable(e),
    }
}

/// Opening the WAL is exclusive on Windows (`share_mode(0)`), so there is
/// nothing to lock. A refused directory is reported as on Unix.
#[cfg(not(unix))]
pub fn acquire_wal_lock(wal_path: &Path) -> WalLockOutcome {
    match in_trusted_dir(&expand_tilde(wal_path), ensure_trusted_dir) {
        Err(e) if DirRefused::in_error(&e).is_some() => WalLockOutcome::Unavailable(e),
        _ => WalLockOutcome::Held(WalLock { _file: None }),
    }
}

/// `<file name>.<suffix>` next to the WAL at `wal_path`.
fn sibling_path(wal_path: &Path, suffix: &str) -> PathBuf {
    let name = wal_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("energy-wal.bin");
    wal_path.with_file_name(format!("{name}.{suffix}"))
}

/// What a starting server gets from its WAL.
#[cfg(feature = "cli")]
pub(crate) struct WalStartup {
    pub(crate) replay: WalReplayIndex,
    /// Whether this process writes the WAL. `false` while another instance
    /// does, and when its directory was refused.
    pub(crate) persist: bool,
    /// Keep it until the final flush is done.
    pub(crate) lock: Option<WalLock>,
}

/// How long a starting server waits for another one to release the lock. A
/// predecessor that is shutting down keeps it while open requests drain (3 s,
/// `api::shutdown::DRAIN_LIMIT`) and during its final flush.
#[cfg(feature = "cli")]
pub(crate) const LOCK_WAIT: Duration = Duration::from_secs(6);

/// How much longer than its wait a lock attempt may take. A network
/// filesystem without a lock service can block it.
#[cfg(feature = "cli")]
const LOCK_GRACE: Duration = Duration::from_secs(4);

/// [`acquire_wal_lock`], repeated for up to `wait` while another process
/// holds the lock.
#[cfg(feature = "cli")]
fn acquire_wal_lock_within(wal_path: &Path, wait: Duration) -> WalLockOutcome {
    let deadline = std::time::Instant::now() + wait;
    loop {
        let outcome = acquire_wal_lock(wal_path);
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() || !matches!(outcome, WalLockOutcome::HeldByOther) {
            return outcome;
        }
        std::thread::sleep(left.min(Duration::from_millis(100)));
    }
}

/// Lock and replay the WAL for a starting server, off the async workers.
///
/// The lock comes first, so that no other instance adds records between the
/// replay and the first flush. Neither failure stops the server. A directory
/// that [`in_trusted_dir`] refuses is not used at all. `lock_wait`
/// is [`LOCK_WAIT`] except in tests.
#[cfg(feature = "cli")]
pub(crate) async fn start(wal_path: &Path, lock_wait: Duration) -> WalStartup {
    let path = wal_path.to_path_buf();
    let attempt = tokio::task::spawn_blocking(move || acquire_wal_lock_within(&path, lock_wait));
    // A lock granted after the timeout is released with the unused result.
    let outcome = match tokio::time::timeout(lock_wait + LOCK_GRACE, attempt).await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(e)) => WalLockOutcome::Unavailable(io::Error::other(e)),
        Err(_) => WalLockOutcome::Unavailable(io::ErrorKind::TimedOut.into()),
    };
    let (persist, lock) = match outcome {
        WalLockOutcome::Held(lock) => (true, Some(lock)),
        WalLockOutcome::HeldByOther => {
            tracing::warn!(
                "energy WAL: another all-smi is using {}. This instance starts from the recorded \
                 totals and does not persist its own. Give each instance its own energy.wal_path",
                wal_path.display()
            );
            (false, None)
        }
        WalLockOutcome::Unavailable(e) if DirRefused::in_error(&e).is_some() => {
            tracing::warn!(
                "energy WAL: not using {}: {e}. Until the next start, energy counters start from \
                 zero and stay in memory. A file that is already there is left as it is",
                wal_path.display()
            );
            return WalStartup {
                replay: WalReplayIndex::unloaded(),
                persist: false,
                lock: None,
            };
        }
        WalLockOutcome::Unavailable(e) => {
            tracing::warn!(
                "energy WAL: cannot lock {}: {e}; continuing without the lock. Make sure that no \
                 other all-smi uses this file",
                wal_path.display()
            );
            (true, None)
        }
    };
    WalStartup {
        replay: replay_at_startup(wal_path.to_path_buf()).await,
        persist,
        lock,
    }
}

/// Hash-keyed map produced by [`replay_from_path`] and consumed by
/// [`WalReplayIndex::seed_if_matches`] once the live label set is known.
#[derive(Clone, Debug, Default)]
pub struct WalReplayIndex {
    entries: std::collections::HashMap<(u64, u64), f64>,
    source: ReplaySource,
    /// The file had more devices than fit. Compacting it would delete the
    /// totals of the others.
    skipped_devices: bool,
}

/// What a [`WalReplayIndex`] knows about the file on disk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ReplaySource {
    /// No replay was attempted.
    #[default]
    NotReplayed,
    /// The file was read when it was this long.
    Loaded { file_len: u64 },
    /// The replay failed, so the file may hold totals nobody loaded.
    Failed,
}

impl WalReplayIndex {
    fn loaded(file_len: u64) -> Self {
        Self {
            source: ReplaySource::Loaded { file_len },
            ..Self::default()
        }
    }

    /// The index to keep when [`replay_from_path`] failed: empty, and it
    /// stops the flush task from compacting the file, which would delete
    /// the records that were not read.
    pub fn unloaded() -> Self {
        Self {
            source: ReplaySource::Failed,
            ..Self::default()
        }
    }

    #[cfg(feature = "cli")]
    fn is_unloaded(&self) -> bool {
        self.source == ReplaySource::Failed
    }

    /// Length of the part of the file whose totals this process has. `None`
    /// after a failed replay, where the length does not matter because the
    /// file must not be compacted at all.
    fn known_len(&self) -> Option<u64> {
        match self.source {
            ReplaySource::Loaded { file_len } => Some(file_len),
            ReplaySource::NotReplayed => Some(0),
            ReplaySource::Failed => None,
        }
    }

    /// Add `joules` to the existing entry for `(host_hash, device_hash)`.
    ///
    /// Respects the [`MAX_DEVICES`] cardinality cap: once the index
    /// already contains that many distinct pairs, new pairs are
    /// dropped and the index is marked incomplete. Existing pairs keep
    /// accumulating normally.
    fn accumulate(&mut self, host_hash: u64, device_hash: u64, joules: f64) {
        let pair = (host_hash, device_hash);
        if self.entries.len() >= MAX_DEVICES && !self.entries.contains_key(&pair) {
            self.skipped_devices = true;
            return;
        }
        *self.entries.entry(pair).or_insert(0.0) += joules;
    }

    /// Returns the replayed Joule total for a given `(host_hash,
    /// device_hash)` pair, or `None` if the WAL did not mention it.
    pub fn lookup(&self, host_hash: u64, device_hash: u64) -> Option<f64> {
        self.entries.get(&(host_hash, device_hash)).copied()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// The totals no live device has claimed yet, as WAL records.
    fn unclaimed(&self) -> impl Iterator<Item = WalRecord> + '_ {
        self.entries
            .iter()
            .map(|(&(host_hash, device_hash), &joules)| WalRecord {
                host_hash,
                device_hash,
                joules,
            })
    }

    /// If `key` matches a replayed `(host_hash, device_hash)` pair,
    /// seed the integrator's lifetime counter for that key with the
    /// WAL's accumulated Joules and remove the matched entry so a
    /// later call with the same key does not double-seed.
    ///
    /// While the integrator has no room for the device, the total stays here
    /// so that compaction still carries it.
    ///
    /// Returns the number of Joules seeded (0.0 if no match).
    pub fn seed_if_matches(&mut self, key: &EnergyKey, integrator: &mut PowerIntegrator) -> f64 {
        if !integrator.can_track(key) {
            return 0.0;
        }
        let hash_pair = (key.host_hash(), key.device_hash());
        if let Some(joules) = self.entries.remove(&hash_pair) {
            integrator.seed_lifetime(key.clone(), joules);
            return joules;
        }
        0.0
    }

    /// Take over the lifetime total of a device the integrator evicts, as if
    /// it had been replayed. Returns `false`, without taking it, when the
    /// index is full.
    #[cfg(feature = "cli")]
    pub(crate) fn park(&mut self, key: &EnergyKey, joules: f64) -> bool {
        if !joules.is_finite() || joules <= 0.0 {
            // Nothing to keep.
            return true;
        }
        let pair = (key.host_hash(), key.device_hash());
        if self.entries.len() >= MAX_DEVICES && !self.entries.contains_key(&pair) {
            return false;
        }
        *self.entries.entry(pair).or_insert(0.0) += joules;
        true
    }
}

/// One record of a compacted WAL: a device's lifetime total.
#[derive(Clone, Copy, Debug)]
struct WalRecord {
    host_hash: u64,
    device_hash: u64,
    joules: f64,
}

impl WalRecord {
    fn new(key: &EnergyKey, joules: f64) -> Self {
        Self {
            host_hash: key.host_hash(),
            device_hash: key.device_hash(),
            joules,
        }
    }
}

/// Append-only writer for the energy WAL.
///
/// Dropping it writes out what is still buffered, ignoring errors.
#[derive(Debug)]
pub struct WalWriter {
    writer: BufWriter<File>,
    /// Length of the file when it was opened.
    opened_len: u64,
}

impl WalWriter {
    /// Open the WAL file at `path`, creating the parent directory if
    /// necessary. Existing records are preserved (the writer appends
    /// at the end of the file). Fails if [`in_trusted_dir`] refuses the
    /// directory.
    ///
    /// Blocks for up to a second on Windows while another process holds the
    /// file.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = in_trusted_dir(&expand_tilde(path.as_ref()), create_trusted_dir)?;
        Self::open_file(&path, false)
    }

    /// Open `path`, or create it and fail if it exists.
    fn open_file(path: &Path, create_new: bool) -> io::Result<Self> {
        let mut file = while_busy(FileOp::Open, || {
            #[cfg(test)]
            faults::check(path, faults::Fault::Open)?;
            open_secure_append(path, create_new)
        })?;
        let opened_len = file.metadata()?.len();
        // A crash can leave part of a record at the end. Records appended
        // after it would be off their boundaries and replay as garbage, so
        // complete it. The missing bytes include the top of `joules_delta`,
        // so the padded record is worth nothing. Truncating instead needs
        // more than append access on Windows.
        let torn = (opened_len % RECORD_LEN as u64) as usize;
        if torn != 0 {
            file.write_all(&[0u8; RECORD_LEN][torn..])?;
        }
        Ok(Self {
            writer: BufWriter::new(file),
            opened_len,
        })
    }

    /// Append a single record.
    ///
    /// On an error the record was not taken. On success it is buffered, and
    /// stays buffered if a later flush fails.
    pub fn write_record(
        &mut self,
        host_hash: u64,
        device_hash: u64,
        joules: f64,
    ) -> io::Result<()> {
        if !joules.is_finite() || joules <= 0.0 {
            return Ok(());
        }
        let mut buf = [0u8; RECORD_LEN];
        buf[0..8].copy_from_slice(&host_hash.to_le_bytes());
        buf[8..16].copy_from_slice(&device_hash.to_le_bytes());
        buf[16..24].copy_from_slice(&joules.to_le_bytes());
        self.writer.write_all(&buf)
    }

    /// Flush buffered writes to disk and `fsync` the underlying file.
    ///
    /// A crash before `flush` returns may leave a torn final record on
    /// disk; the replay logic is written to tolerate that.
    pub fn flush_and_fsync(&mut self) -> io::Result<()> {
        self.writer.flush()?;
        self.writer.get_ref().sync_data()
    }

    /// Current length of the file, without what is still buffered.
    fn file_len(&self) -> io::Result<u64> {
        Ok(self.writer.get_ref().metadata()?.len())
    }
}

/// Handle returned by [`spawn_wal_flush_task`].
///
/// Owns both the task's `JoinHandle` and the oneshot sender used to
/// request a final flush on shutdown. Callers hand this to the signal
/// handler so a graceful `SIGTERM` / `Ctrl+C` can persist the last
/// accumulated deltas before the process exits.
#[cfg(feature = "cli")]
pub struct WalFlushHandle {
    pub join: tokio::task::JoinHandle<()>,
    pub shutdown: tokio::sync::oneshot::Sender<()>,
}

#[cfg(feature = "cli")]
impl WalFlushHandle {
    /// Trigger a final flush-and-fsync and wait for the task to exit.
    ///
    /// If the WAL file is held by another process, the wait is bounded: each
    /// file operation of the final flush gives up after about a second.
    /// The `JoinHandle` is always awaited so any panic inside the task
    /// is surfaced through `JoinError`.
    pub async fn shutdown(self) {
        // If the receiver has already been dropped (task exited), the
        // send is a no-op.
        let _ = self.shutdown.send(());
        if let Err(e) = self.join.await {
            tracing::warn!("energy WAL flush task terminated abnormally: {e}");
        }
    }
}

/// Convenience: spawn a background tokio task that flushes
/// `integrator.drain_wal_deltas()` to `path` every `flush_interval`.
///
/// The flush batch (write + fsync) runs inside
/// [`tokio::task::spawn_blocking`] so a slow / stalled filesystem
/// (NFS timeout, SAN failover, container-volume contention) cannot
/// stall a tokio worker thread and starve the rest of the runtime.
///
/// `shared_state` exposes the integrator to the task; we clone the
/// handle rather than sharing a `&mut PowerIntegrator` across threads.
/// When the WAL file cannot be opened, the task logs it, leaves the deltas
/// pending in the integrator, and tries again on every cycle and at
/// shutdown, so persistence resumes once the file is available.
///
/// The returned [`WalFlushHandle`] can be used to request a final
/// flush-and-fsync on shutdown (e.g. from a `SIGTERM` / `Ctrl+C`
/// handler) so the last batch of accumulated deltas is not lost.
///
/// When the file grows past [`WAL_MAX_BYTES`], the task compacts it
/// in place by rewriting a single-record-per-device snapshot atomically
/// via `.tmp` + fsync + rename, reusing the secure-append open pattern
/// so the new file is still `O_NOFOLLOW` + `0o600`. It does not when the
/// file may hold records this process has not loaded (module docs, "When
/// the file is not available"), so put the result of [`replay_from_path`]
/// into `AppState::energy_wal_replay` first.
#[cfg(feature = "cli")]
pub fn spawn_wal_flush_task(
    shared_state: std::sync::Arc<tokio::sync::RwLock<crate::app_state::AppState>>,
    wal_path: PathBuf,
    flush_interval: std::time::Duration,
) -> WalFlushHandle {
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let join = tokio::spawn(async move {
        let known_len = shared_state.read().await.energy_wal_replay.known_len();
        let mut session = WalSession::new(known_len);
        session.ensure_writer(&wal_path, Cycle::Periodic).await;
        let mut ticker = tokio::time::interval(flush_interval);
        // Skip the immediate firing; the first flush happens after
        // `flush_interval` so we never write before any samples have
        // been integrated.
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            tokio::select! {
                // After a slow cycle both can be ready, and another periodic
                // cycle would delay the shutdown.
                biased;
                _ = &mut shutdown_rx => {
                    tracing::debug!("energy WAL: shutdown requested; performing final flush");
                    flush_cycle(&mut session, &wal_path, &shared_state, Cycle::Final).await;
                    return;
                }
                _ = ticker.tick() => {}
            }
            flush_cycle(&mut session, &wal_path, &shared_state, Cycle::Periodic).await;
        }
    });
    WalFlushHandle {
        join,
        shutdown: shutdown_tx,
    }
}

/// Whether another flush cycle follows, which decides if a failure is
/// retried.
#[cfg(feature = "cli")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cycle {
    Periodic,
    Final,
}

/// Logs a kind of failure when it starts and when it is over, not on every
/// cycle in between.
#[cfg(feature = "cli")]
#[derive(Debug, Default)]
struct FailureLog {
    failing: bool,
}

#[cfg(feature = "cli")]
impl FailureLog {
    /// `action` reads like "writing to".
    fn note(&mut self, action: &str, wal_path: &Path, error: Option<&io::Error>, cycle: Cycle) {
        let path = wal_path.display();
        let was_failing = std::mem::replace(&mut self.failing, error.is_some());
        match error {
            None if was_failing => tracing::info!("energy WAL: {action} {path} works again"),
            None => {}
            Some(e) if cycle == Cycle::Final => tracing::warn!(
                "energy WAL: {action} {path} failed: {e}; this was the final flush, so it is not \
                 retried"
            ),
            Some(e) if was_failing => {
                tracing::trace!("energy WAL: {action} {path} still fails: {e}");
            }
            Some(e) => {
                tracing::warn!("energy WAL: {action} {path} failed: {e}; retrying on every flush")
            }
        }
    }
}

/// What the flush task keeps from one cycle to the next.
#[cfg(feature = "cli")]
#[derive(Debug)]
struct WalSession {
    /// `None` while the file cannot be opened.
    writer: Option<WalWriter>,
    /// Without a writer, the file length this process last knew. `None`
    /// means the file is taken as it is found.
    known_len: Option<u64>,
    /// The file changed while there was no writer, so it may hold another
    /// process's records and must not be compacted.
    foreign_records: bool,
    outage_logged: bool,
    compaction_skip_logged: bool,
    writes: FailureLog,
    compactions: FailureLog,
}

#[cfg(feature = "cli")]
impl WalSession {
    fn new(known_len: Option<u64>) -> Self {
        Self {
            writer: None,
            known_len,
            foreign_records: false,
            outage_logged: false,
            compaction_skip_logged: false,
            writes: FailureLog::default(),
            compactions: FailureLog::default(),
        }
    }

    /// Open the file if there is no writer.
    async fn ensure_writer(&mut self, wal_path: &Path, cycle: Cycle) {
        if self.writer.is_some() {
            return;
        }
        let path = wal_path.to_path_buf();
        let result = tokio::task::spawn_blocking(move || {
            WalWriter::open(&path).map_err(|e| (e, path_len(&path)))
        })
        .await
        .unwrap_or_else(|e| Err((io::Error::other(e), None)));
        match result {
            Ok(writer) => self.attach(writer, wal_path),
            Err((e, len)) => {
                // Whatever appears from here on is someone else's.
                self.known_len.get_or_insert(len.unwrap_or(0));
                self.log_outage(wal_path, &e, cycle);
            }
        }
    }

    /// Continue with `writer`, after checking that the file is the one this
    /// process last knew.
    fn attach(&mut self, writer: WalWriter, wal_path: &Path) {
        let found = writer.opened_len;
        if let Some(known) = self.known_len.take()
            && known != found
        {
            self.foreign_records = true;
            tracing::warn!(
                "energy WAL: {} has {found} bytes, but this process last knew {known}. The file \
                 was not replayed, or another all-smi is using it. New energy is appended, but \
                 this process will not compact the file",
                wal_path.display()
            );
        }
        if std::mem::take(&mut self.outage_logged) {
            tracing::info!(
                "energy WAL: {} is available again; the pending energy is written now",
                wal_path.display()
            );
        }
        self.writer = Some(writer);
    }

    /// Log a failed open once per outage, and again when it is final.
    fn log_outage(&mut self, wal_path: &Path, e: &io::Error, cycle: Cycle) {
        let path = wal_path.display();
        if cycle == Cycle::Final {
            tracing::warn!(
                "energy WAL: failed to open {path} ({e}) at the final flush; not retried, so \
                 energy counted since the last successful flush is not persisted"
            );
        } else if std::mem::replace(&mut self.outage_logged, true) {
            tracing::trace!("energy WAL: {path} is still not available ({e})");
        } else {
            tracing::warn!(
                "energy WAL: failed to open {path} ({e}); retrying on every flush and at \
                 shutdown. Until then counters are in-memory only"
            );
        }
    }

    /// Get a writer again after a blocking WAL task panicked with the last
    /// one. How much of its batch reached the file is unknown, so the batch
    /// is not repeated: that could count it twice.
    async fn recover_from_panic(
        &mut self,
        wal_path: &Path,
        e: &tokio::task::JoinError,
        cycle: Cycle,
    ) {
        tracing::error!("energy WAL: blocking flush task panicked: {e}");
        self.ensure_writer(wal_path, cycle).await;
    }

    /// Whether the file may hold records that this process's totals do not
    /// include. Logs the first time it keeps a due compaction from running.
    fn must_not_compact(
        &mut self,
        wal_path: &Path,
        replay_failed: bool,
        too_many_devices: bool,
    ) -> bool {
        if !self.foreign_records && !replay_failed && !too_many_devices {
            return false;
        }
        if std::mem::replace(&mut self.compaction_skip_logged, true) {
            return true;
        }
        if too_many_devices {
            tracing::warn!(
                "energy WAL: {} is due for compaction but has the totals of more than \
                 {MAX_DEVICES} devices, which cannot all be loaded; it keeps growing, also after \
                 a restart",
                wal_path.display()
            );
        } else {
            tracing::warn!(
                "energy WAL: {} is due for compaction but may hold totals this process has not \
                 loaded; it keeps growing until all-smi restarts",
                wal_path.display()
            );
        }
        true
    }
}

/// Length of the file at `path`, 0 if there is none, `None` if unknown.
/// Symlinks are not followed.
fn path_len(path: &Path) -> Option<u64> {
    match fs::symlink_metadata(expand_tilde(path)) {
        Ok(meta) => Some(meta.len()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Some(0),
        Err(_) => None,
    }
}

#[cfg(test)]
thread_local! {
    /// Number of lifetime snapshots taken on the current thread. Lets the
    /// tests prove [`flush_cycle`] only collects lifetime totals when it
    /// is about to compact (issue #503).
    pub(crate) static LIFETIME_SNAPSHOTS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };

    /// Number of deltas those snapshots drained, the "late" ones.
    pub(crate) static LATE_DELTAS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };

    /// How far ahead of the real clock [`evict_idle_devices`] runs. An
    /// `Instant` an hour in the past does not exist on a machine that has
    /// just booted.
    pub(crate) static EVICTION_CLOCK_AHEAD: std::cell::Cell<Duration> =
        const { std::cell::Cell::new(Duration::ZERO) };
}

/// Take what a compaction needs, under one write lock: the lifetime total
/// of every device, and any deltas integrated since the cycle's first
/// drain.
///
/// The totals include the replayed ones no device has claimed yet. A device
/// claims its total with its first sample, and one that has not had a power
/// reading since the restart may still get one: on Apple Silicon the CPU and
/// the chassis can go without for days (issue #549). Dropping their records
/// here would restart their counters from zero.
///
/// The second drain is what keeps the WAL exact. The lifetime totals
/// already include those late deltas, so leaving them pending would write
/// them again on the next cycle, on top of the compacted record, and a
/// replay would count them twice. The caller writes them only if the
/// compaction fails and the old file stays in place.
#[cfg(feature = "cli")]
async fn compaction_snapshot(
    shared_state: &std::sync::Arc<tokio::sync::RwLock<crate::app_state::AppState>>,
) -> (Vec<(EnergyKey, f64)>, Vec<WalRecord>) {
    #[cfg(test)]
    LIFETIME_SNAPSHOTS.with(|count| count.set(count.get() + 1));

    let mut state = shared_state.write().await;
    let late_deltas = state.energy.integrator_mut().drain_wal_deltas();
    #[cfg(test)]
    LATE_DELTAS.with(|count| count.set(count.get() + late_deltas.len()));
    let lifetime: Vec<WalRecord> = state
        .energy
        .integrator()
        .iter_stats()
        .map(|s| WalRecord::new(s.key, s.lifetime_joules))
        .chain(state.energy_wal_replay.unclaimed())
        .collect();
    (late_deltas, lifetime)
}

/// Append `deltas` and sync them. Returns the ones the writer did not take,
/// for [`PowerIntegrator::restore_wal_deltas`], and the first error. After a
/// failed sync the deltas are still in the writer's buffer, which the next
/// sync writes out.
#[cfg(feature = "cli")]
fn append_deltas(
    writer: &mut WalWriter,
    #[cfg_attr(not(test), allow(unused_variables))] wal_path: &Path,
    mut deltas: Vec<(EnergyKey, f64)>,
) -> (Vec<(EnergyKey, f64)>, Option<io::Error>) {
    let mut taken = 0;
    let mut error = None;
    for (key, joules) in &deltas {
        #[cfg(test)]
        if let Err(e) = faults::check(wal_path, faults::Fault::Write) {
            error = Some(e);
            break;
        }
        if let Err(e) = writer.write_record(key.host_hash(), key.device_hash(), *joules) {
            error = Some(e);
            break;
        }
        taken += 1;
    }
    #[cfg(test)]
    if let Err(e) = faults::check(wal_path, faults::Fault::Sync) {
        return (deltas.split_off(taken), Some(e));
    }
    if let Err(e) = writer.flush_and_fsync() {
        error.get_or_insert(e);
    }
    (deltas.split_off(taken), error)
}

/// Perform one drain + write + fsync cycle. The blocking file work is
/// executed on `spawn_blocking` so a hanging filesystem does not stall
/// the tokio worker.
///
/// Deltas are drained only once there is a writer to take them, and the ones
/// that do not reach the file go back to the integrator.
///
/// The lifetime totals of every device are only needed to compact, which
/// happens when the file passes [`WAL_MAX_BYTES`] (16 MiB). The file size
/// is therefore checked first, in the blocking closure, and the totals are
/// collected under a second short lock only when compaction is due,
/// instead of cloning every device's key on every cycle (issue #503).
/// The final cycle leaves compaction to the next start, to keep the
/// shutdown short.
#[cfg(feature = "cli")]
async fn flush_cycle(
    session: &mut WalSession,
    wal_path: &Path,
    shared_state: &std::sync::Arc<tokio::sync::RwLock<crate::app_state::AppState>>,
    cycle: Cycle,
) {
    session.ensure_writer(wal_path, cycle).await;
    let Some(mut writer) = session.writer.take() else {
        return;
    };

    let (deltas, replay_failed, too_many_devices) = {
        let mut state = shared_state.write().await;
        let replay_failed = state.energy_wal_replay.is_unloaded();
        let too_many_devices = state.energy_wal_replay.skipped_devices;
        let deltas = state.energy.integrator_mut().drain_wal_deltas();
        (deltas, replay_failed, too_many_devices)
    };
    let path = wal_path.to_path_buf();
    let result = tokio::task::spawn_blocking(move || {
        let (unwritten, error) = append_deltas(&mut writer, &path, deltas);
        #[cfg(test)]
        faults::check(&path, faults::Fault::Panic).unwrap();
        // Size-triggered compaction: rewrite the WAL with exactly one
        // record per device so a long-running process does not grow the
        // file indefinitely.
        let too_large = writer.file_len().is_ok_and(|len| len > WAL_MAX_BYTES);
        (writer, unwritten, error, too_large)
    })
    .await;
    let (writer, unwritten, error, too_large) = match result {
        Ok(done) => done,
        Err(e) => return session.recover_from_panic(wal_path, &e, cycle).await,
    };
    let all_written = unwritten.is_empty() && error.is_none();
    restore_deltas(shared_state, unwritten).await;
    let writes = &mut session.writes;
    writes.note("writing to", wal_path, error.as_ref(), cycle);
    if all_written && cycle == Cycle::Periodic {
        evict_idle_devices(shared_state).await;
    }
    if !too_large
        || cycle == Cycle::Final
        || session.must_not_compact(wal_path, replay_failed, too_many_devices)
    {
        session.writer = Some(writer);
        return;
    }

    let (late_deltas, lifetime_snapshot) = compaction_snapshot(shared_state).await;
    let path = wal_path.to_path_buf();
    let result = tokio::task::spawn_blocking(move || {
        let mut outcome = compact_wal(writer, &path, &lifetime_snapshot);
        let (unwritten, error) = match &mut outcome {
            // The new file already includes the late deltas.
            Compaction::Replaced(_) => (Vec::new(), None),
            // The old file is still the WAL and does not contain them.
            Compaction::NotReplaced { next, .. } => match &mut next.writer {
                Ok(writer) => append_deltas(writer, &path, late_deltas),
                Err(_) => (late_deltas, None),
            },
        };
        (outcome, unwritten, error)
    })
    .await;
    let (outcome, unwritten, error) = match result {
        Ok(done) => done,
        Err(e) => return session.recover_from_panic(wal_path, &e, cycle).await,
    };
    restore_deltas(shared_state, unwritten).await;
    if error.is_some() {
        let writes = &mut session.writes;
        writes.note("writing to", wal_path, error.as_ref(), cycle);
    }

    let (next, error) = match outcome {
        Compaction::Replaced(next) => (next, None),
        Compaction::NotReplaced { next, error } => (next, Some(error)),
    };
    let compactions = &mut session.compactions;
    compactions.note("compacting", wal_path, error.as_ref(), cycle);
    session.known_len = Some(next.expected_len);
    match next.writer {
        Ok(writer) => session.attach(writer, wal_path),
        Err(e) => session.log_outage(wal_path, &e, cycle),
    }
}

/// Evict idle devices and keep their totals in the replay index.
///
/// Only called after a cycle that wrote everything, and it only evicts
/// devices with nothing pending. The file then holds each evicted total
/// already, so nothing is lost if the process dies before it compacts.
#[cfg(feature = "cli")]
async fn evict_idle_devices(
    shared_state: &std::sync::Arc<tokio::sync::RwLock<crate::app_state::AppState>>,
) {
    let now = std::time::Instant::now();
    #[cfg(test)]
    let now = now + EVICTION_CLOCK_AHEAD.get();

    let mut state = shared_state.write().await;
    let state = &mut *state;
    let index = &mut state.energy_wal_replay;
    state
        .energy
        .integrator_mut()
        .evict_idle(now, true, |key, joules| index.park(key, joules));
}

/// Put deltas that did not reach the file back, for the next cycle.
#[cfg(feature = "cli")]
async fn restore_deltas(
    shared_state: &std::sync::Arc<tokio::sync::RwLock<crate::app_state::AppState>>,
    deltas: Vec<(EnergyKey, f64)>,
) {
    if !deltas.is_empty() {
        let mut state = shared_state.write().await;
        state.energy.integrator_mut().restore_wal_deltas(deltas);
    }
}

/// Which file is the WAL after [`compact_wal`]. That decides what happens to
/// the deltas drained with the snapshot, so it is a type rather than a flag.
#[derive(Debug)]
enum Compaction {
    /// The compacted file is in place. It includes those deltas, and writing
    /// them again would count them twice.
    Replaced(NextWriter),
    /// The old file is still in place and lacks them.
    NotReplaced { next: NextWriter, error: io::Error },
}

/// The writer to go on with after a compaction attempt.
#[derive(Debug)]
struct NextWriter {
    writer: io::Result<WalWriter>,
    /// Length the file has if no other process changed it.
    expected_len: u64,
}

impl NextWriter {
    /// The old writer, never closed.
    fn kept(writer: WalWriter) -> Self {
        Self {
            expected_len: writer.opened_len,
            writer: Ok(writer),
        }
    }

    fn reopen(wal_path: &Path, expected_len: u64) -> Self {
        Self {
            writer: WalWriter::open(wal_path),
            expected_len,
        }
    }
}

/// Rewrite the WAL file atomically from the given lifetime snapshot.
///
/// Writes to `<path>.tmp` with the same `O_NOFOLLOW` + `0o600`
/// hardening, fsyncs, then renames into place. The old writer stays open
/// until the new file is complete, so a failure up to that point does not
/// put the running WAL at risk.
fn compact_wal(
    mut old_writer: WalWriter,
    wal_path: &Path,
    lifetime_snapshot: &[WalRecord],
) -> Compaction {
    let resolved = match in_trusted_dir(&expand_tilde(wal_path), ensure_trusted_dir) {
        Ok(path) => path,
        Err(error) => {
            return Compaction::NotReplaced {
                next: NextWriter::kept(old_writer),
                error,
            };
        }
    };
    let tmp_path = sibling_path(&resolved, "tmp");

    let prepared = write_compacted(&tmp_path, lifetime_snapshot).and_then(|new_len| {
        // Nothing may be left in the buffer when the writer is dropped,
        // where an error would go unnoticed.
        old_writer.flush_and_fsync()?;
        Ok((new_len, old_writer.file_len()?))
    });
    let (new_len, old_len) = match prepared {
        Ok(lengths) => lengths,
        Err(error) => {
            let _ = fs::remove_file(&tmp_path);
            return Compaction::NotReplaced {
                next: NextWriter::kept(old_writer),
                error,
            };
        }
    };

    // Close the file BEFORE the rename: on Windows an open handle would
    // block it.
    drop(old_writer);
    if let Err(error) = replace_wal(&tmp_path, &resolved, old_len) {
        let _ = fs::remove_file(&tmp_path);
        return Compaction::NotReplaced {
            next: NextWriter::reopen(wal_path, old_len),
            error,
        };
    }
    Compaction::Replaced(NextWriter::reopen(wal_path, new_len))
}

/// Write the compacted records to `tmp_path`. Returns the file's length.
fn write_compacted(tmp_path: &Path, records: &[WalRecord]) -> io::Result<u64> {
    // Remove a stale `.tmp` from a prior failed compaction, or a symlink
    // someone put there (not its target). `create_new` then guarantees that
    // the file is ours and empty.
    match while_busy(FileOp::Open, || fs::remove_file(tmp_path)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut tmp = WalWriter::open_file(tmp_path, true)?;
    for record in records {
        tmp.write_record(record.host_hash, record.device_hash, record.joules)?;
    }
    tmp.flush_and_fsync()?;
    tmp.file_len()
}

/// Rename the compacted file over the WAL, unless the WAL is no longer
/// `expected_len` long. It is closed at this point, so another all-smi can
/// open it and append while the rename waits.
fn replace_wal(tmp_path: &Path, wal_path: &Path, expected_len: u64) -> io::Result<()> {
    while_busy(FileOp::Rename, || {
        #[cfg(test)]
        faults::check(wal_path, faults::Fault::Rename)?;
        if let Ok(meta) = fs::symlink_metadata(wal_path)
            && meta.len() != expected_len
        {
            return Err(io::Error::other(
                "another process changed the file during compaction",
            ));
        }
        fs::rename(tmp_path, wal_path)
    })
}

/// Say what to do about a refused WAL directory.
fn with_remedy(refused: DirRefused) -> DirRefused {
    let remedy = if refused.is_symlink {
        "Set ALL_SMI_ENERGY_WAL_PATH to a file in the directory that the link points to"
    } else {
        "Set ALL_SMI_ENERGY_WAL_PATH to a file in a directory that only root can write to, or, \
         under sudo, use `sudo -H`"
    };
    DirRefused {
        reason: format!("{refused}. {remedy}"),
        ..refused
    }
}

/// `path` in the directory that `resolve` returns for its parent: one of
/// [`create_trusted_dir`] and [`ensure_trusted_dir`], which refuse a symbolic
/// link and, for root, a directory that another user controls.
fn in_trusted_dir(path: &Path, resolve: fn(&Path) -> io::Result<PathBuf>) -> io::Result<PathBuf> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Ok(path.to_path_buf());
    };
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let dir = resolve(parent).map_err(|e| match DirRefused::in_error(&e) {
        Some(refused) => with_remedy(refused.clone()).into(),
        None => e,
    })?;
    Ok(dir.join(name))
}

/// Fail unless `path` is a regular file. `symlink_metadata` does NOT
/// traverse a link, so a pre-planted
/// `~/.cache/all-smi/energy-wal.bin -> /etc/shadow` is refused before we
/// ever call `open`. So is a FIFO, whose open could wait forever, and a
/// device, whose open can have side effects.
fn require_regular_path(path: &Path) -> io::Result<()> {
    let file_type = fs::symlink_metadata(path)?.file_type();
    if file_type.is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing to use energy WAL at {} — path is a symlink",
                path.display()
            ),
        ));
    }
    require_regular(file_type, path)
}

/// The same check for what was actually opened, in case the path changed in
/// between.
fn require_regular(file_type: fs::FileType, path: &Path) -> io::Result<()> {
    if file_type.is_file() {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("energy WAL at {} is not a regular file", path.display()),
    ))
}

/// Secure-append file handle.
///
/// Mirrors the `O_NOFOLLOW` + `0o600` hardening already applied by
/// [`crate::record::writer`] and [`crate::snapshot`]. We allow the file
/// to exist (this is the whole point of the WAL — it accumulates across
/// invocations) but refuse to follow a symlink at the WAL path. With
/// `create_new` the file must not exist yet.
fn open_secure_append(path: &Path, create_new: bool) -> io::Result<File> {
    match require_regular_path(path) {
        // It is created below.
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        result => result?,
    }

    let mut file = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            OpenOptions::new()
                .create(true)
                .create_new(create_new)
                .append(true)
                .read(true)
                // `O_NONBLOCK` keeps the open of a FIFO that replaced
                // the file after the check from waiting. It does nothing
                // to a regular file.
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .mode(0o600)
                .open(path)?
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            OpenOptions::new()
                .create(true)
                .create_new(create_new)
                .append(true)
                .read(true)
                .share_mode(0)
                .open(path)?
        }
        #[cfg(not(any(unix, windows)))]
        {
            OpenOptions::new()
                .create(true)
                .create_new(create_new)
                .append(true)
                .read(true)
                .open(path)?
        }
    };

    require_regular(file.metadata()?.file_type(), path)?;

    // Seek to end of file in case the append flag was not enough on
    // some platforms (tests, tmpfs, certain filesystems).
    file.seek(SeekFrom::End(0))?;
    Ok(file)
}

/// Secure-read file handle for replay.
///
/// Like [`open_secure_append`], refuses anything but a regular file and
/// does not traverse a symlink at the given path. Used by [`replay_from_path`] so a pre-planted symlink
/// cannot redirect the reader to an arbitrary file.
fn open_secure_read(path: &Path) -> io::Result<File> {
    require_regular_path(path)?;
    let file = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)?
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            OpenOptions::new().read(true).share_mode(0).open(path)?
        }
        #[cfg(not(any(unix, windows)))]
        {
            OpenOptions::new().read(true).open(path)?
        }
    };
    require_regular(file.metadata()?.file_type(), path)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::test_env::trusted_tempdir as tempdir;
    use std::fs;

    #[test]
    fn write_then_replay_round_trips() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("energy-wal.bin");

        {
            let mut writer = WalWriter::open(&path).unwrap();
            writer.write_record(1, 2, 100.0).unwrap();
            writer.write_record(1, 2, 50.0).unwrap();
            writer.write_record(3, 4, 200.0).unwrap();
            writer.flush_and_fsync().unwrap();
        }

        let mut integ = PowerIntegrator::default();
        let index = replay_from_path(&path, &mut integ).unwrap();

        assert_eq!(index.lookup(1, 2), Some(150.0));
        assert_eq!(index.lookup(3, 4), Some(200.0));
        assert_eq!(index.len(), 2);
    }

    #[test]
    fn seed_if_matches_migrates_replay_into_live_key() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("energy-wal.bin");

        let live_key = EnergyKey::gpu("host-a", "uuid-0");
        let host_hash = live_key.host_hash();
        let device_hash = live_key.device_hash();

        {
            let mut writer = WalWriter::open(&path).unwrap();
            writer
                .write_record(host_hash, device_hash, 5_000.0)
                .unwrap();
            writer.flush_and_fsync().unwrap();
        }

        let mut integ = PowerIntegrator::default();
        let mut index = replay_from_path(&path, &mut integ).unwrap();
        assert_eq!(index.len(), 1);
        assert_eq!(integ.lifetime_joules(&live_key), 0.0);

        // First-sample seeding populates the integrator and shrinks
        // the index.
        let seeded = index.seed_if_matches(&live_key, &mut integ);
        assert_eq!(seeded, 5_000.0);
        assert_eq!(integ.lifetime_joules(&live_key), 5_000.0);
        assert_eq!(index.len(), 0);

        // A second call is a no-op — the match was consumed.
        let seeded2 = index.seed_if_matches(&live_key, &mut integ);
        assert_eq!(seeded2, 0.0);
        assert_eq!(integ.lifetime_joules(&live_key), 5_000.0);
    }

    /// A file as released binaries wrote it, spelled out byte by byte so
    /// that it does not depend on this build's hash or writer.
    #[test]
    fn a_wal_from_an_earlier_release_replays_with_the_same_totals() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("energy-wal.bin");
        let host_a = 0xca7a_efab_4d38_167a_u64;
        let gpu_uuid_0 = 0x6246_eb05_0349_3692_u64;
        let cpu = 0x3bc8_9835_ca6d_9267_u64;
        let mut bytes = Vec::new();
        for (device, joules) in [(gpu_uuid_0, 1_000.0_f64), (cpu, 70.0), (gpu_uuid_0, 234.5)] {
            bytes.extend(host_a.to_le_bytes());
            bytes.extend(device.to_le_bytes());
            bytes.extend(joules.to_le_bytes());
        }
        fs::write(&path, bytes).unwrap();

        let mut integ = PowerIntegrator::default();
        let mut index = replay_from_path(&path, &mut integ).unwrap();
        for (key, joules) in [
            (EnergyKey::gpu("host-a", "uuid-0"), 1_234.5),
            (EnergyKey::cpu("host-a"), 70.0),
        ] {
            assert_eq!(index.seed_if_matches(&key, &mut integ), joules);
            assert_eq!(integ.lifetime_joules(&key), joules);
        }
        assert!(index.is_empty());
    }

    #[test]
    fn a_replayed_total_stays_in_the_index_while_the_integrator_is_full() {
        let now = std::time::Instant::now();
        let mut integ = PowerIntegrator::default();
        for i in 0..MAX_DEVICES {
            integ.record_sample(EnergyKey::gpu("host", format!("uuid-{i}")), now, 100.0);
        }
        let key = EnergyKey::gpu("host", "uuid-new");
        let pair = (key.host_hash(), key.device_hash());
        let mut index = WalReplayIndex::default();
        index.accumulate(pair.0, pair.1, 500.0);

        assert_eq!(index.seed_if_matches(&key, &mut integ), 0.0);
        assert_eq!(index.lookup(pair.0, pair.1), Some(500.0));

        // Once there is room, the device gets its total.
        let later = now + crate::metrics::energy::IDLE_EVICT_AFTER;
        integ.evict_idle(later, false, |_, _| true);
        assert_eq!(index.seed_if_matches(&key, &mut integ), 500.0);
        assert_eq!(integ.lifetime_joules(&key), 500.0);
    }

    #[cfg(feature = "cli")]
    #[test]
    fn a_full_index_refuses_new_totals_and_adds_to_known_ones() {
        let mut index = WalReplayIndex::default();
        let known = EnergyKey::gpu("host", "uuid-known");
        let new = EnergyKey::gpu("host", "uuid-new");
        assert!(index.park(&known, 1.0));
        for i in 1..MAX_DEVICES as u64 {
            index.accumulate(i, i, 1.0);
        }
        assert_eq!(index.len(), MAX_DEVICES);
        assert!(!index.park(&new, 5.0));
        assert!(index.park(&new, 0.0), "there is nothing to keep");
        assert!(index.park(&known, 5.0));
        assert_eq!(
            index.lookup(known.host_hash(), known.device_hash()),
            Some(6.0)
        );
        assert_eq!(index.len(), MAX_DEVICES);
    }

    #[cfg(unix)]
    #[test]
    fn a_second_lock_on_the_same_wal_is_refused_until_the_first_is_dropped() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let path = dir.path().join("cache").join("energy-wal.bin");

        let first = acquire_wal_lock(&path);
        assert!(matches!(first, WalLockOutcome::Held(_)), "{first:?}");
        let second = acquire_wal_lock(&path);
        assert!(matches!(second, WalLockOutcome::HeldByOther), "{second:?}");
        drop(first);
        // A process that another test is spawning holds a copy of the
        // descriptor until its `exec`.
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let mut third = acquire_wal_lock(&path);
        while matches!(third, WalLockOutcome::HeldByOther) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            third = acquire_wal_lock(&path);
        }
        assert!(matches!(third, WalLockOutcome::Held(_)), "{third:?}");

        assert!(!path.exists(), "locking does not create the WAL");
        let lock_file = path.with_file_name("energy-wal.bin.lock");
        let mode = fs::metadata(lock_file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_at_the_lock_path_is_refused() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("energy-wal.bin");
        let target = dir.path().join("target");
        fs::write(&target, "keep").unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("energy-wal.bin.lock")).unwrap();

        let outcome = acquire_wal_lock(&path);
        assert!(
            matches!(&outcome, WalLockOutcome::Unavailable(e)
                if e.kind() == io::ErrorKind::PermissionDenied),
            "{outcome:?}"
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
    }

    #[test]
    fn missing_wal_returns_empty_index() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("does-not-exist.bin");
        let mut integ = PowerIntegrator::default();
        let index = replay_from_path(&path, &mut integ).unwrap();
        assert!(index.is_empty());
    }

    #[test]
    fn torn_final_record_is_discarded() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("energy-wal.bin");

        {
            let mut writer = WalWriter::open(&path).unwrap();
            writer.write_record(1, 2, 100.0).unwrap();
            writer.write_record(3, 4, 200.0).unwrap();
            writer.flush_and_fsync().unwrap();
        }

        // Truncate mid-record to simulate a crash: leave the first
        // record intact (24 bytes) plus 12 bytes of a second record.
        let metadata = fs::metadata(&path).unwrap();
        assert_eq!(metadata.len(), (RECORD_LEN * 2) as u64);

        let truncated = (RECORD_LEN + 12) as u64;
        let f = OpenOptions::new().write(true).open(&path).unwrap();
        f.set_len(truncated).unwrap();
        // Windows refuses the reopen below while this handle is alive
        // (os error 32). Unix does not, which is why the leak went
        // unnoticed. Close it before replaying rather than relying on
        // end-of-scope.
        drop(f);

        let mut integ = PowerIntegrator::default();
        let index = replay_from_path(&path, &mut integ).unwrap();
        assert_eq!(index.len(), 1);
        assert_eq!(index.lookup(1, 2), Some(100.0));
        assert_eq!(index.lookup(3, 4), None);
    }

    #[cfg(unix)]
    #[test]
    fn wal_file_is_mode_0o600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let path = dir.path().join("energy-wal.bin");
        {
            let mut writer = WalWriter::open(&path).unwrap();
            writer.write_record(1, 2, 10.0).unwrap();
            writer.flush_and_fsync().unwrap();
        }
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "WAL file must be 0o600, got {mode:o}");
    }

    #[cfg(unix)]
    #[test]
    fn wal_refuses_symlink_path() {
        use std::os::unix::fs::symlink;
        let dir = tempdir().unwrap();
        let target = dir.path().join("actual-target");
        let link = dir.path().join("energy-wal.bin");
        fs::write(&target, b"existing").unwrap();
        symlink(&target, &link).unwrap();

        let err = WalWriter::open(&link).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    #[cfg(unix)]
    #[test]
    fn wal_refuses_a_symlinked_parent_directory() {
        use std::os::unix::fs::symlink;
        let dir = tempdir().unwrap();
        let target = dir.path().join("elsewhere");
        let link = dir.path().join("all-smi");
        fs::create_dir(&target).unwrap();
        symlink(&target, &link).unwrap();
        let path = link.join("energy-wal.bin");

        let err = WalWriter::open(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        // The operator reads this in the log, so it has to say what to do.
        assert!(err.to_string().contains("ALL_SMI_ENERGY_WAL_PATH"), "{err}");
        // The lock file is created first, so it needs the same check.
        let lock = acquire_wal_lock(&path);
        assert!(matches!(lock, WalLockOutcome::Unavailable(_)), "{lock:?}");
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0);

        // Nor is a file behind the link replayed.
        fs::write(target.join("energy-wal.bin"), [0u8; RECORD_LEN]).unwrap();
        let err = replay_from_path(&path, &mut PowerIntegrator::default()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn non_positive_records_are_ignored_on_write_and_replay() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("energy-wal.bin");

        {
            let mut writer = WalWriter::open(&path).unwrap();
            writer.write_record(1, 2, 100.0).unwrap();
            writer.write_record(1, 2, 0.0).unwrap();
            writer.write_record(1, 2, f64::NAN).unwrap();
            writer.write_record(1, 2, -5.0).unwrap();
            writer.flush_and_fsync().unwrap();
        }

        let mut integ = PowerIntegrator::default();
        let index = replay_from_path(&path, &mut integ).unwrap();
        assert_eq!(index.lookup(1, 2), Some(100.0));
    }

    #[cfg(unix)]
    #[test]
    fn wal_replay_refuses_symlink_path() {
        use std::os::unix::fs::symlink;
        let dir = tempdir().unwrap();
        let target = dir.path().join("actual-target");
        let link = dir.path().join("energy-wal.bin");
        // Write a real WAL file so the symlink target is non-empty.
        {
            let mut writer = WalWriter::open(&target).unwrap();
            writer.write_record(1, 2, 100.0).unwrap();
            writer.flush_and_fsync().unwrap();
        }
        symlink(&target, &link).unwrap();

        let mut integ = PowerIntegrator::default();
        let err = replay_from_path(&link, &mut integ).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn wal_replay_drops_excess_device_cardinality() {
        // Stage MAX_DEVICES + 50 unique (host_hash, device_hash) pairs
        // in the file and verify WalReplayIndex::accumulate refuses to
        // grow past MAX_DEVICES.
        use crate::metrics::energy::MAX_DEVICES;
        let dir = tempdir().unwrap();
        let path = dir.path().join("energy-wal.bin");
        {
            let mut writer = WalWriter::open(&path).unwrap();
            for i in 0..(MAX_DEVICES as u64 + 50) {
                writer.write_record(i, i + 1, 1.0).unwrap();
            }
            writer.flush_and_fsync().unwrap();
        }
        let mut integ = PowerIntegrator::default();
        let index = replay_from_path(&path, &mut integ).unwrap();
        assert_eq!(index.len(), MAX_DEVICES);
    }

    #[test]
    fn compaction_rewrites_wal_under_threshold() {
        // Exercise `compact_wal` directly to confirm it produces a
        // valid O_NOFOLLOW + 0o600 file with exactly one record per
        // live key.
        let dir = tempdir().unwrap();
        let path = dir.path().join("energy-wal.bin");
        // Seed an existing WAL so the writer has something to replace.
        {
            let mut writer = WalWriter::open(&path).unwrap();
            writer.write_record(1, 2, 50.0).unwrap();
            writer.write_record(1, 2, 25.0).unwrap(); // would replay as 75.0
            writer.flush_and_fsync().unwrap();
        }
        let writer = WalWriter::open(&path).unwrap();
        let live_key = EnergyKey::gpu("host-a", "uuid-0");
        let snapshot = [WalRecord::new(&live_key, 5_000.0)];
        let outcome = compact_wal(writer, &path, &snapshot);
        assert!(
            matches!(&outcome, Compaction::Replaced(next) if next.writer.is_ok()),
            "compaction succeeds: {outcome:?}"
        );
        drop(outcome);

        // The rewritten file must contain exactly one record matching
        // the snapshot.
        let mut integ = PowerIntegrator::default();
        let index = replay_from_path(&path, &mut integ).unwrap();
        assert_eq!(index.len(), 1);
        assert_eq!(
            index.lookup(live_key.host_hash(), live_key.device_hash()),
            Some(5_000.0)
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "compacted WAL must be 0o600, got {mode:o}");
        }
    }

    #[test]
    fn expand_tilde_replaces_home_prefix() {
        // Compares against `dirs::home_dir()` rather than forcing `HOME`,
        // which is both portable and safe. `expand_tilde` resolves through
        // `dirs::home_dir()`, and that reads `USERPROFILE` on Windows, so
        // overriding `HOME` changed nothing there and the assertion saw the
        // real profile directory. Dropping the override also removes the
        // `unsafe` env mutation the old comment admitted was a race. This is
        // the shape `common::paths`'s own tilde tests already use.
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let expanded = expand_tilde(Path::new("~/.cache/all-smi/energy-wal.bin"));
        assert_eq!(expanded, home.join(".cache/all-smi/energy-wal.bin"));
        let unchanged = expand_tilde(Path::new("/absolute/path"));
        assert_eq!(unchanged, PathBuf::from("/absolute/path"));
    }

    /// Verify that `WalFlushHandle::shutdown()` terminates the background
    /// flush task and persists any pending deltas accumulated before the
    /// signal is sent.
    ///
    /// This exercises the graceful-shutdown path: a SIGTERM / Ctrl+C
    /// handler calls `.shutdown()`, which fires the oneshot and waits
    /// for the task's final `flush_cycle` to complete. Without this
    /// path the last batch of Joules (up to one flush interval's worth)
    /// would be lost across a restart, causing the Prometheus counter to
    /// silently reset.
    #[cfg(feature = "cli")]
    #[tokio::test]
    async fn wal_flush_handle_shutdown_persists_pending_deltas() {
        use crate::app_state::AppState;
        use crate::metrics::energy::{EnergyKey, PowerIntegrator};
        use std::sync::Arc;
        use tokio::sync::RwLock;

        let dir = crate::common::test_env::trusted_tempdir().unwrap();
        let wal_path = dir.path().join("shutdown-test.bin");

        // Build a minimal AppState with one GPU sample already integrated
        // so there is a non-zero WAL delta to flush on shutdown.
        let state = Arc::new(RwLock::new(AppState::new()));
        {
            let mut s = state.write().await;
            let key = EnergyKey::gpu("test-host", "uuid-shutdown");
            let origin = std::time::Instant::now();
            s.energy
                .integrator_mut()
                .record_sample(key.clone(), origin, 300.0);
            s.energy.integrator_mut().record_sample(
                key.clone(),
                origin + std::time::Duration::from_secs(10),
                300.0,
            );
        }

        // Spawn the WAL task with a very long flush interval so only the
        // shutdown-triggered flush runs during the test.
        let handle = crate::metrics::energy_wal::spawn_wal_flush_task(
            state.clone(),
            wal_path.clone(),
            std::time::Duration::from_secs(3600),
        );

        // Trigger graceful shutdown. This must return within a reasonable
        // time (a panicking join would surface as a test failure).
        handle.shutdown().await;

        // The file must exist and contain at least one valid record —
        // proving that the final flush ran before the task exited.
        let mut integ = PowerIntegrator::default();
        let index = replay_from_path(&wal_path, &mut integ).unwrap();
        assert!(
            !index.is_empty(),
            "shutdown must flush pending deltas to disk; WAL index is empty"
        );
    }
}

#[cfg(all(test, feature = "cli"))]
#[path = "energy_wal_flush_tests.rs"]
mod flush_tests;

#[cfg(all(test, feature = "cli"))]
mod outage_tests;
