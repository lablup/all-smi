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

//! Lifecycle of the `hl-smi -l` child.
//!
//! One monitor thread starts the child, watches it and replaces it. No lock is
//! held while it spawns, waits or sleeps, so a stuck child never blocks a
//! collection tick, the panic hook or `shutdown`. The child sits in a slot
//! together with the `running` flag: `shutdown` clears both in one step, and a
//! child started meanwhile is refused by the slot and stopped by the monitor.

use crate::device::common::tool_path::HL_SMI;
use crate::device::common::warn_throttled;
use crate::device::readers::common_cache::RetryGate;
use crate::utils::command::new_command;
use crate::utils::command_timeout::{check_unfinished_runs, kill_tree_and_reap, stop_child};
use std::io::{self, BufReader};
use std::panic::{self, AssertUnwindSafe};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::config::HlsmiConfig;
use super::store::MetricsStore;
use super::stream::{SnapshotAccumulator, pump_hlsmi_line};

/// Delay before hl-smi is started again after a failure, doubling up to
/// [`RESTART_MAX_BACKOFF`].
const RESTART_INITIAL_BACKOFF: Duration = Duration::from_secs(5);
const RESTART_MAX_BACKOFF: Duration = Duration::from_secs(300);

/// How long hl-smi may take to exit on SIGTERM.
const TERMINATE_GRACE: Duration = Duration::from_millis(100);

/// How long `shutdown` waits for the monitor thread. It can be inside a spawn,
/// or reaping a child, which takes a fraction of this.
const MONITOR_JOIN_LIMIT: Duration = Duration::from_secs(1);

/// Names hl-smi in the count of children that did not die when killed.
const LABEL: &str = "hl-smi";

/// Builds the command to run; tests substitute a script.
type CommandFactory = Arc<dyn Fn(&HlsmiConfig) -> io::Result<Command> + Send + Sync>;

/// `hl-smi` with the arguments of `config`. Looked up on every start, so a
/// tool installed or moved after all-smi started is found.
fn hlsmi_command(config: &HlsmiConfig) -> io::Result<Command> {
    let mut cmd = new_command(HL_SMI.require()?);
    cmd.args(config.get_hlsmi_args());
    Ok(cmd)
}

/// A started child that has not been reaped.
struct Running {
    child: Child,
    started_at: Instant,
    /// Tells the reader thread that its child has been given up.
    given_up: Arc<AtomicBool>,
}

#[derive(Default)]
struct Slot {
    /// Cleared by shutdown. The slot accepts no child afterwards.
    running: bool,
    child: Option<Running>,
}

type SharedSlot = Arc<Mutex<Slot>>;

fn lock(slot: &Mutex<Slot>) -> MutexGuard<'_, Slot> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Close the slot and hand out the child that was in it.
fn close(slot: &mut Slot) -> Option<Child> {
    slot.running = false;
    slot.child.take().map(give_up)
}

fn give_up(running: Running) -> Child {
    running.given_up.store(true, Ordering::Relaxed);
    running.child
}

/// How a child ended.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Ended {
    lived: Duration,
    /// It produced at least one complete snapshot.
    delivered: bool,
}

/// Whether hl-smi should be started at `now`, given how the previous child
/// ended if that has just been seen. `None` with an empty slot means that an
/// earlier start failed or is backed off.
///
/// A child that died early or never delivered anything is a failure, and so
/// starts or lengthens the back-off. One that worked is replaced at once.
fn restart_due(gate: &RetryGate, now: Instant, ended: Option<Ended>, min_life: Duration) -> bool {
    if ended.is_some_and(|ended| ended.lived < min_life || !ended.delivered) {
        gate.fail_with_backoff(now, RESTART_INITIAL_BACKOFF, RESTART_MAX_BACKOFF);
    }
    !gate.is_blocked(now)
}

/// The state of the slot after a look at the child.
enum Look {
    /// The manager is shutting down.
    Closed,
    Alive,
    Empty,
    /// The child exited and is reaped, and the slot is empty.
    Exited(Ended),
    /// The child is alive but silent, and has been taken out of the slot.
    Silent(Child, Ended),
}

/// Keeps one hl-smi running. Owned by the monitor thread.
struct Supervisor {
    slot: SharedSlot,
    store: Arc<MetricsStore>,
    config: HlsmiConfig,
    command: CommandFactory,
    gate: RetryGate,
}

impl Supervisor {
    /// Look at the child once and start or replace it if that is due. Returns
    /// `false` when the manager is shutting down.
    fn tick(&self, now: Instant) -> bool {
        let look = self.look(now);
        let ended = match look {
            Look::Closed => return false,
            Look::Alive => return true,
            Look::Empty => None,
            Look::Exited(ended) => {
                warn_throttled("hlsmi.exited", || {
                    "hl-smi exited and will be restarted".to_string()
                });
                Some(ended)
            }
            Look::Silent(child, ended) => {
                warn_throttled("hlsmi.silent", || {
                    "hl-smi stopped reporting devices and will be restarted".to_string()
                });
                stop_child(LABEL, child);
                Some(ended)
            }
        };
        let min_life = Duration::from_secs(2 * self.config.monitor_interval_secs);
        if restart_due(&self.gate, now, ended, min_life)
            && let Err(error) = self.start_child(now)
        {
            self.gate
                .fail_with_backoff(now, RESTART_INITIAL_BACKOFF, RESTART_MAX_BACKOFF);
            warn_throttled("hlsmi.start", || {
                format!("Failed to start hl-smi, will retry: {error}")
            });
        }
        true
    }

    /// Reap the child if it has exited, and take it out of the slot when it
    /// has to be replaced.
    fn look(&self, now: Instant) -> Look {
        // The store is asked before the slot is locked, so the two locks are
        // never held together.
        let last_push = self.store.last_push();
        let mut slot = lock(&self.slot);
        if !slot.running {
            return Look::Closed;
        }
        let Some(running) = slot.child.as_mut() else {
            return Look::Empty;
        };
        let ended = Ended {
            lived: now.saturating_duration_since(running.started_at),
            delivered: last_push.is_some_and(|at| at >= running.started_at),
        };
        if ended.delivered {
            // Data, not a successful start, is what proves the tool works.
            self.gate.clear();
        }
        // An error means the child was reaped elsewhere. Either way its PID
        // may be reused from now on, so it leaves the slot and `shutdown`
        // cannot signal it.
        if !matches!(running.child.try_wait(), Ok(None)) {
            let _ = slot.child.take().map(give_up);
            return Look::Exited(ended);
        }
        // A hung child never exits. It gets twice the time after which its
        // data is stale: a slow start is not a hang.
        let heard_at = last_push.map_or(running.started_at, |at| at.max(running.started_at));
        if now.saturating_duration_since(heard_at) <= 2 * self.store.stale_after() {
            return Look::Alive;
        }
        match slot.child.take() {
            Some(running) => Look::Silent(give_up(running), ended),
            None => Look::Empty,
        }
    }

    /// Start hl-smi with a thread reading its output and put it in the slot.
    fn start_child(&self, now: Instant) -> io::Result<()> {
        // Children that did not die when killed must not pile up.
        check_unfinished_runs(LABEL)?;
        let mut cmd = (self.command)(&self.config)?;
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        // Create a new process group so we can kill all children
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }

        // What the previous child reported is not current any more.
        self.store.clear();
        let mut child = cmd.spawn()?;
        let given_up = Arc::new(AtomicBool::new(false));
        if let Err(error) = self.start_reader(&mut child, &given_up) {
            stop_child(LABEL, child);
            return Err(error);
        }

        let refused = {
            let mut slot = lock(&self.slot);
            let running = Running {
                child,
                started_at: now,
                given_up,
            };
            if slot.running {
                slot.child = Some(running);
                None
            } else {
                Some(running)
            }
        };
        if let Some(running) = refused {
            // Shutdown began while the child was being started.
            stop_child(LABEL, give_up(running));
        }
        Ok(())
    }

    fn start_reader(&self, child: &mut Child, given_up: &Arc<AtomicBool>) -> io::Result<()> {
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("no stdout"))?;
        let store = Arc::clone(&self.store);
        let given_up = Arc::clone(given_up);
        // Start reader thread with panic catching
        thread::Builder::new()
            .name("hl-smi-reader".to_string())
            .spawn(move || {
                let _ = panic::catch_unwind(AssertUnwindSafe(|| {
                    Self::reader_thread(stdout, &store, &given_up);
                }));
            })?;
        Ok(())
    }

    /// Reader thread that processes stdout from hl-smi until it ends or the
    /// child is given up. Leaving closes the pipe, and an hl-smi that keeps
    /// running regardless is replaced as silent.
    fn reader_thread(
        stdout: std::process::ChildStdout,
        store: &MetricsStore,
        given_up: &AtomicBool,
    ) {
        let mut reader = BufReader::new(stdout);
        let mut acc = SnapshotAccumulator::default();
        while !given_up.load(Ordering::Relaxed) && pump_hlsmi_line(&mut reader, &mut acc, store) {}
    }
}

/// Manages the hl-smi subprocess lifecycle
pub struct ProcessManager {
    slot: SharedSlot,
    config: HlsmiConfig,
    store: Arc<MetricsStore>,
    command: CommandFactory,
    /// Wakes the monitor thread out of its interval wait on shutdown.
    monitor_shutdown_tx: Option<Sender<()>>,
    /// Joined by `shutdown`, unless it does not end in time.
    monitor_handle: Option<JoinHandle<()>>,
}

impl ProcessManager {
    /// Create a new ProcessManager
    pub fn new(config: HlsmiConfig, store: Arc<MetricsStore>) -> Self {
        Self::with_command(config, store, Arc::new(hlsmi_command))
    }

    fn with_command(
        config: HlsmiConfig,
        store: Arc<MetricsStore>,
        command: CommandFactory,
    ) -> Self {
        Self {
            slot: SharedSlot::default(),
            config,
            store,
            command,
            monitor_shutdown_tx: None,
            monitor_handle: None,
        }
    }

    /// Start the monitoring thread, which starts hl-smi.
    ///
    /// Fails only when the thread cannot be created. A missing hl-smi is
    /// looked for again, and one that does not work is started again, with a
    /// back-off between the attempts.
    pub fn start(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        // The panic hook that kills the child is installed once per process
        // by the manager (`manager::install_panic_hook`), not here: wrapping
        // the hook on every start grew the chain by one layer per cycle.
        lock(&self.slot).running = true;
        self.start_monitor_thread()?;
        Ok(())
    }

    /// Start a background thread to monitor the process.
    ///
    /// The thread waits on a shutdown channel between checks instead of
    /// sleeping, so `shutdown` can wake it and join it (issue #501).
    fn start_monitor_thread(&mut self) -> io::Result<()> {
        let supervisor = Supervisor {
            slot: Arc::clone(&self.slot),
            store: Arc::clone(&self.store),
            config: self.config.clone(),
            command: Arc::clone(&self.command),
            gate: RetryGate::new(),
        };
        let interval = Duration::from_secs(self.config.monitor_interval_secs);
        let (shutdown_tx, shutdown_rx) = mpsc::channel::<()>();

        let handle = thread::Builder::new()
            .name("hl-smi-monitor".to_string())
            .spawn(move || {
                while supervisor.tick(Instant::now()) {
                    // Any other outcome is a shutdown signal or a dropped sender.
                    if shutdown_rx.recv_timeout(interval) != Err(RecvTimeoutError::Timeout) {
                        break;
                    }
                }
            })?;
        self.monitor_shutdown_tx = Some(shutdown_tx);
        self.monitor_handle = Some(handle);
        Ok(())
    }

    /// Stop hl-smi and the monitor thread. Every wait in here is bounded.
    pub fn shutdown(&mut self) {
        // From here on the slot refuses a child, so a restart the monitor is
        // in the middle of cannot leave a new one behind.
        let child = close(&mut lock(&self.slot));

        if let Some(tx) = self.monitor_shutdown_tx.take() {
            let _ = tx.send(());
        }

        // Kill only the process we started
        if let Some(child) = child {
            if let Ok(pgid) = libc::pid_t::try_from(child.id()) {
                // SAFETY: `killpg` takes plain integers. The child leads the
                // group `pgid` (`process_group(0)` at spawn) and is unreaped,
                // so the ID cannot have been reused.
                unsafe {
                    libc::killpg(pgid, libc::SIGTERM);
                }
                // The child is not reaped during the wait: that keeps the
                // group ID valid for the SIGKILL `stop_child` sends.
                thread::sleep(TERMINATE_GRACE);
            }
            stop_child(LABEL, child);
        }

        if let Some(handle) = self.monitor_handle.take()
            && handle.thread().id() != thread::current().id()
        {
            // Never self-join: if shutdown ever runs on the monitor thread
            // itself, the signal above already ends its loop.
            join_within(handle, MONITOR_JOIN_LIMIT);
        }
    }

    /// Kill the child from the panic hook.
    ///
    /// Uses `try_lock` only: the panicking thread may hold the lock, and
    /// blocking inside a panic hook would deadlock the process.
    pub(super) fn kill_child_on_panic(&self) {
        let child = match self.slot.try_lock() {
            Ok(mut slot) => close(&mut slot),
            Err(_) => return,
        };
        if let Some(child) = child {
            let _ = kill_tree_and_reap(child);
        }
    }

    /// Check if the process is running (test use only)
    #[cfg(test)]
    pub(super) fn is_running(&self) -> bool {
        lock(&self.slot).running
    }
}

/// Join `handle` if it ends within `limit`, otherwise leave it on its own.
fn join_within(handle: JoinHandle<()>, limit: Duration) {
    let deadline = Instant::now() + limit;
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let _ = handle.join();
}

impl Drop for ProcessManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
#[path = "process_tests.rs"]
mod tests;
