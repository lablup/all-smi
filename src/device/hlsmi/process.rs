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
use crate::utils::command_timeout::{check_unfinished_runs, stop_run};
use std::io::{self, BufReader};
use std::panic::{self, AssertUnwindSafe};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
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

/// Pause of the reader thread, see [`SnapshotAccumulator::take_pause`].
const READER_PAUSE: Duration = Duration::from_millis(100);

/// Names hl-smi in the count of runs that did not end when killed.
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
    /// Disconnects when the reader thread ends.
    reader_done: Receiver<()>,
}

impl Running {
    /// Whether the child has exited, found out without reaping it: until it is
    /// reaped its PID, and with it the group ID, cannot be reused. `None` when
    /// it was reaped elsewhere.
    fn has_exited(&self) -> Option<bool> {
        // SAFETY: an all-zero `siginfo_t` is valid. `waitid` writes to it only
        // during the call. After it succeeded, `si_pid` is the child's PID, or
        // still 0 when the child has not exited.
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
            if libc::waitid(libc::P_PID, self.child.id(), &mut info, flags) == 0 {
                return Some(info.si_pid() != 0);
            }
        }
        let error = io::Error::last_os_error();
        (error.raw_os_error() != Some(libc::ECHILD)).then_some(false)
    }

    /// Signal everything in the child's process group.
    fn signal_group(&self, signal: libc::c_int) {
        if let Ok(pgid) = libc::pid_t::try_from(self.child.id()) {
            // SAFETY: `killpg` takes plain integers. The child leads the group
            // `pgid` (`process_group(0)` at spawn) and is unreaped as long as
            // `self` exists, so the ID cannot have been reused.
            unsafe {
                libc::killpg(pgid, signal);
            }
        }
    }

    /// Kill and reap the child and whatever is left in its group. A reader
    /// thread that does not end, because a process that left the group holds
    /// the pipe, counts as an unfinished run.
    fn stop(self, label: &str) {
        self.given_up.store(true, Ordering::Release);
        stop_run(label, Some(self.child), vec![self.reader_done]);
    }

    /// [`Self::stop`] for a child that was reaped elsewhere.
    fn abandon(self, label: &str) {
        self.given_up.store(true, Ordering::Release);
        stop_run(label, None, vec![self.reader_done]);
    }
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
fn close(slot: &mut Slot) -> Option<Running> {
    slot.running = false;
    slot.child.take()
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
    /// The child exited, but is not reaped. It has left the slot.
    Exited(Running, Ended),
    /// The child was reaped elsewhere. It has left the slot.
    Reaped(Running, Ended),
    /// The child is alive but silent. It has left the slot.
    Silent(Running, Ended),
}

/// Keeps one hl-smi running. Owned by the monitor thread.
struct Supervisor {
    slot: SharedSlot,
    store: Arc<MetricsStore>,
    config: HlsmiConfig,
    command: CommandFactory,
    gate: RetryGate,
    /// [`LABEL`], except in tests.
    label: &'static str,
}

impl Supervisor {
    /// Look at the child once and start or replace it if that is due. Returns
    /// `false` when the manager is shutting down.
    fn tick(&self, now: Instant) -> bool {
        // The warning comes after the child is dealt with: writing it can
        // block on the terminal.
        const EXITED: &str = "hl-smi exited and will be restarted";
        let ended = match self.look(now) {
            Look::Closed => return false,
            Look::Alive => return true,
            Look::Empty => None,
            Look::Exited(running, ended) => {
                running.stop(self.label);
                warn_throttled("hlsmi.exited", || EXITED.to_string());
                Some(ended)
            }
            Look::Reaped(running, ended) => {
                running.abandon(self.label);
                warn_throttled("hlsmi.exited", || EXITED.to_string());
                Some(ended)
            }
            Look::Silent(running, ended) => {
                running.stop(self.label);
                warn_throttled("hlsmi.silent", || {
                    "hl-smi stopped reporting devices and will be restarted".to_string()
                });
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

    /// Take the child out of the slot when it has to be replaced.
    fn look(&self, now: Instant) -> Look {
        // The store is asked before the slot is locked, so the two locks are
        // never held together.
        let last_push = self.store.last_push();
        let mut slot = lock(&self.slot);
        if !slot.running {
            return Look::Closed;
        }
        let Some(running) = slot.child.take() else {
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
        match running.has_exited() {
            Some(false) => {}
            Some(true) => return Look::Exited(running, ended),
            None => return Look::Reaped(running, ended),
        }
        // A hung child never exits.
        let heard_at = last_push.map_or(running.started_at, |at| at.max(running.started_at));
        if now.saturating_duration_since(heard_at) > self.config.silent_after() {
            return Look::Silent(running, ended);
        }
        slot.child = Some(running);
        Look::Alive
    }

    /// Start hl-smi with a thread reading its output and put it in the slot.
    fn start_child(&self, now: Instant) -> io::Result<()> {
        // Runs that did not end when killed must not pile up.
        check_unfinished_runs(self.label)?;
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
        let reader_done = match self.start_reader(&mut child, &given_up) {
            Ok(reader_done) => reader_done,
            Err(error) => {
                stop_run(self.label, Some(child), Vec::new());
                return Err(error);
            }
        };

        let refused = {
            let mut slot = lock(&self.slot);
            let running = Running {
                child,
                started_at: now,
                given_up,
                reader_done,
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
            running.stop(self.label);
        }
        Ok(())
    }

    /// The returned receiver disconnects when the thread ends.
    fn start_reader(
        &self,
        child: &mut Child,
        given_up: &Arc<AtomicBool>,
    ) -> io::Result<Receiver<()>> {
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("no stdout"))?;
        let store = Arc::clone(&self.store);
        let given_up = Arc::clone(given_up);
        let (done, reader_done) = mpsc::channel();
        // Start reader thread with panic catching
        thread::Builder::new()
            .name("hl-smi-reader".to_string())
            .spawn(move || {
                // Dropped when the thread ends, which is the signal.
                let _done = done;
                // Effective only in builds that unwind: the release binary aborts on panic.
                let _ = panic::catch_unwind(AssertUnwindSafe(|| {
                    Self::reader_thread(stdout, &store, &given_up);
                }));
            })?;
        Ok(reader_done)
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
        while pump_hlsmi_line(&mut reader, &mut acc, store, given_up) {
            if acc.take_pause() {
                thread::sleep(READER_PAUSE);
            }
        }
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
            label: LABEL,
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
        if let Some(running) = child {
            running.signal_group(libc::SIGTERM);
            // The child is not reaped during the wait: that keeps the group ID
            // valid for the SIGKILL that follows.
            thread::sleep(TERMINATE_GRACE);
            running.stop(LABEL);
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
    /// blocking inside a panic hook would deadlock the process. The child is
    /// left in the slot, where the monitor finds it dead and starts another
    /// if the panic was caught and the process goes on.
    pub(super) fn kill_child_on_panic(&self) {
        if let Ok(slot) = self.slot.try_lock()
            && let Some(running) = &slot.child
        {
            running.signal_group(libc::SIGKILL);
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
