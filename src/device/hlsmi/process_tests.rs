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

//! Tests for the hl-smi supervisor. Scripts stand in for hl-smi, and
//! `Supervisor::tick` takes the time, so no test waits for a back-off.

use super::*;
use std::sync::atomic::AtomicUsize;

const ROW: &str =
    "0, UUID-0, HL-325L, 1.22.1, 131072 MiB, 672 MiB, 130400 MiB, 226 W, 850 W, 36 C, 0 %";

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn command(program: &str, args: &[&str]) -> Command {
    let mut cmd = new_command(program);
    cmd.args(args);
    cmd
}

/// A supervisor whose slot is open, and the number of start attempts.
fn supervisor(
    make: impl Fn() -> io::Result<Command> + Send + Sync + 'static,
) -> (Supervisor, Arc<AtomicUsize>) {
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&attempts);
    let config = HlsmiConfig::default();
    assert_eq!(config.monitor_interval_secs, 5);
    let supervisor = Supervisor {
        slot: Arc::new(Mutex::new(Slot {
            running: true,
            child: None,
        })),
        store: Arc::new(MetricsStore::with_stale_after(config.stale_after())),
        config,
        command: Arc::new(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            make()
        }),
        gate: RetryGate::new(),
        label: LABEL,
    };
    (supervisor, attempts)
}

fn has_child(slot: &Mutex<Slot>) -> bool {
    lock(slot).child.is_some()
}

/// Wait until `condition` holds; the caller asserts on the result.
fn eventually(condition: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + secs(10);
    while !condition() {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
    true
}

/// Wait for the child in the slot to exit. It is not reaped, which the
/// supervisor would notice.
fn wait_for_exit(supervisor: &Supervisor) {
    let exited = || {
        let pid = lock(&supervisor.slot).child.as_ref().unwrap().child.id();
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .unwrap()
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z'))
    };
    assert!(eventually(exited), "the child never exited");
}

/// Kill the child in the slot behind the supervisor's back.
fn kill_child(supervisor: &Supervisor) {
    if let Some(running) = &mut lock(&supervisor.slot).child {
        running.child.kill().unwrap();
    }
    wait_for_exit(supervisor);
}

/// Stop whatever a test left in the slot.
fn finish(supervisor: &Supervisor) {
    let running = close(&mut lock(&supervisor.slot));
    if let Some(running) = running {
        running.stop(supervisor.label);
    }
}

/// Whether a process with `marker` among its arguments is running. A zombie
/// has no arguments, so it does not count.
fn is_running(marker: &str) -> bool {
    std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|entry| std::fs::read(entry.path().join("cmdline")).ok())
        .any(|cmdline| {
            cmdline
                .split(|&b| b == 0)
                .any(|arg| arg == marker.as_bytes())
        })
}

#[test]
fn restart_delays_double_to_the_cap() {
    let gate = RetryGate::new();
    let min_life = secs(10);
    let died_at_once = Some(Ended {
        lived: secs(0),
        delivered: false,
    });
    let mut now = Instant::now();
    for delay in [5, 10, 20, 40, 80, 160, 300, 300] {
        assert!(!restart_due(&gate, now, died_at_once, min_life));
        assert!(!restart_due(&gate, now + secs(delay - 1), None, min_life));
        now += secs(delay);
        assert!(restart_due(&gate, now, None, min_life));
    }
}

#[test]
fn only_a_child_that_worked_is_replaced_at_once() {
    for (lived, delivered, due) in [
        (secs(3600), true, true),
        (secs(3600), false, false),
        (secs(9), true, false),
    ] {
        let ended = Some(Ended { lived, delivered });
        let gate = RetryGate::new();
        assert_eq!(
            restart_due(&gate, Instant::now(), ended, secs(10)),
            due,
            "{ended:?}"
        );
    }
}

#[test]
fn an_exited_child_leaves_the_slot_and_is_backed_off() {
    let (supervisor, attempts) = supervisor(|| Ok(command("/bin/true", &[])));
    let mut now = Instant::now();
    assert!(supervisor.tick(now));
    assert!(has_child(&supervisor.slot));

    // Starting it succeeds every time, which must not reset the back-off.
    for (starts, delay) in [5, 10, 20].into_iter().enumerate() {
        wait_for_exit(&supervisor);
        assert!(supervisor.tick(now));
        assert!(!has_child(&supervisor.slot), "a reaped child was kept");
        supervisor.tick(now + secs(delay - 1));
        assert_eq!(attempts.load(Ordering::SeqCst), starts + 1);
        now += secs(delay);
        supervisor.tick(now);
        assert_eq!(attempts.load(Ordering::SeqCst), starts + 2);
    }
    finish(&supervisor);
}

#[test]
fn a_missing_hlsmi_is_looked_for_again() {
    let installed = Arc::new(AtomicBool::new(false));
    let present = Arc::clone(&installed);
    let (supervisor, attempts) = supervisor(move || {
        if present.load(Ordering::SeqCst) {
            Ok(command("/bin/sleep", &["30"]))
        } else {
            Err(io::Error::new(io::ErrorKind::NotFound, "hl-smi not found"))
        }
    });
    let t0 = Instant::now();
    supervisor.tick(t0);
    supervisor.tick(t0 + secs(4));
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert!(!has_child(&supervisor.slot));

    installed.store(true, Ordering::SeqCst);
    supervisor.tick(t0 + secs(5));
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert!(has_child(&supervisor.slot));
    finish(&supervisor);
}

#[test]
fn fresh_data_clears_the_back_off() {
    let (supervisor, attempts) = supervisor(|| Ok(command("/bin/sleep", &["30"])));
    let t0 = Instant::now();
    for _ in 0..4 {
        supervisor
            .gate
            .fail_with_backoff(t0, RESTART_INITIAL_BACKOFF, RESTART_MAX_BACKOFF);
    }
    let t1 = t0 + secs(40);
    supervisor.tick(t1);
    assert!(has_child(&supervisor.slot));

    // The child works for a while and is then killed.
    let t2 = t1 + secs(60);
    supervisor.store.push_section_at(ROW.to_string(), t2);
    assert!(supervisor.tick(t2));
    kill_child(&supervisor);
    supervisor.tick(t2);
    assert_eq!(attempts.load(Ordering::SeqCst), 2, "replaced at once");
    assert!(has_child(&supervisor.slot));
    // What the previous child reported is gone.
    assert!(supervisor.store.get_latest_data_at(t2).is_err());

    // The next failure starts from the initial delay.
    kill_child(&supervisor);
    supervisor.tick(t2);
    supervisor.tick(t2 + secs(5));
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    finish(&supervisor);
}

#[test]
fn a_silent_child_is_replaced() {
    const MARKER: &str = "31.56201";
    let (supervisor, attempts) = supervisor(|| Ok(command("/bin/sleep", &[MARKER])));
    let limit = supervisor.config.silent_after();
    let t0 = Instant::now();
    supervisor.tick(t0);
    assert!(eventually(|| is_running(MARKER)));

    // Data counts as a sign of life.
    let t1 = t0 + limit;
    supervisor.store.push_section_at(ROW.to_string(), t1);
    supervisor.tick(t1 + limit);
    assert!(has_child(&supervisor.slot));

    let t2 = t1 + limit + secs(1);
    supervisor.tick(t2);
    assert!(eventually(|| attempts.load(Ordering::SeqCst) == 2));
    supervisor.tick(t2);
    finish(&supervisor);
    assert!(!is_running(MARKER));
}

#[test]
fn what_an_exited_child_left_in_its_group_is_killed() {
    const MARKER: &str = "31.56205";
    let (supervisor, _) =
        supervisor(|| Ok(command("/bin/sh", &["-c", "/bin/sleep 31.56205 & exit 1"])));
    let t0 = Instant::now();
    supervisor.tick(t0);
    wait_for_exit(&supervisor);
    assert!(eventually(|| is_running(MARKER)));

    supervisor.tick(t0);
    assert!(!has_child(&supervisor.slot));
    assert!(
        eventually(|| !is_running(MARKER)),
        "it outlived the restart"
    );
}

/// A descendant in a group of its own survives the kill and holds the pipe.
#[test]
fn a_reader_held_up_by_an_escaped_descendant_counts_as_unfinished() {
    const MARKER: &str = "6.56206";
    let (mut supervisor, attempts) = supervisor(|| {
        Ok(command(
            "/bin/sh",
            &["-c", "/usr/bin/setsid /bin/sleep 6.56206 & exit 1"],
        ))
    });
    supervisor.label = "test: hl-smi leaves descendants";
    let mut now = Instant::now();
    supervisor.tick(now);
    while has_child(&supervisor.slot) {
        // Only once it is out of the group does it survive.
        wait_for_exit(&supervisor);
        thread::sleep(Duration::from_millis(100));
        supervisor.tick(now);
        now += RESTART_MAX_BACKOFF;
        supervisor.tick(now);
        assert!(attempts.load(Ordering::SeqCst) <= 8, "never refused");
    }
    assert_eq!(attempts.load(Ordering::SeqCst), 8);

    // They end, and hl-smi is started again.
    assert!(eventually(|| !is_running(MARKER)));
    thread::sleep(Duration::from_millis(50));
    supervisor.tick(now + RESTART_MAX_BACKOFF);
    assert_eq!(attempts.load(Ordering::SeqCst), 9);
    finish(&supervisor);
}

/// Rows that come without a pause must not keep a core busy.
#[test]
fn endless_rows_are_read_at_a_limited_rate() {
    let store = Arc::new(MetricsStore::new());
    let mut manager = manager(
        "exec /usr/bin/yes '0, U, HL-325L, 1.22.1, 1 MiB, 1 MiB, 0 MiB, 1 W, 2 W, 36 C, 0 %'",
        &store,
    );
    manager.start().unwrap();
    assert!(eventually(|| store.pushes() > 0));
    thread::sleep(Duration::from_millis(400));
    let pushes = store.pushes();
    manager.shutdown();
    assert!(pushes < 20, "{pushes} snapshots");
}

#[test]
fn a_child_started_during_shutdown_is_stopped() {
    const MARKER: &str = "31.56202";
    let (mut supervisor, _) = supervisor(|| Ok(command("/bin/true", &[])));
    let slot = Arc::clone(&supervisor.slot);
    supervisor.command = Arc::new(move |_| {
        // Shutdown closes the slot while the monitor is starting hl-smi.
        assert!(close(&mut lock(&slot)).is_none());
        Ok(command("/bin/sleep", &[MARKER]))
    });

    assert!(supervisor.tick(Instant::now()));
    assert!(!has_child(&supervisor.slot));
    assert!(!is_running(MARKER), "a child was left running");
    assert!(!supervisor.tick(Instant::now()), "the monitor must end");
}

#[test]
fn no_lock_is_held_while_a_child_is_started() {
    let (mut supervisor, _) = supervisor(|| Ok(command("/bin/true", &[])));
    let slot = Arc::clone(&supervisor.slot);
    let store = Arc::clone(&supervisor.store);
    supervisor.command = Arc::new(move |_| {
        assert!(slot.try_lock().is_ok());
        assert!(store.get_latest_data().is_err());
        Err(io::ErrorKind::NotFound.into())
    });
    assert!(supervisor.tick(Instant::now()));
}

/// A manager whose hl-smi is `script`.
fn manager(script: &'static str, store: &Arc<MetricsStore>) -> ProcessManager {
    ProcessManager::with_command(
        HlsmiConfig::default(),
        Arc::clone(store),
        Arc::new(move |_| Ok(command("/bin/sh", &["-c", script]))),
    )
}

#[test]
fn data_flows_until_shutdown_stops_the_child_and_its_descendants() {
    // Ignores SIGTERM, so shutdown has to follow up.
    const SCRIPT: &str = "trap '' TERM; while :; do echo \
        '0, UUID-0, HL-325L, 1.22.1, 1 MiB, 1 MiB, 0 MiB, 1 W, 2 W, 36 C, 0 %'; \
        /bin/sleep 0.0156203; done";
    let store = Arc::new(MetricsStore::new());
    let mut manager = manager(SCRIPT, &store);
    manager.start().unwrap();
    assert!(manager.is_running());
    assert!(eventually(|| store.get_latest_data().is_ok()));

    let started = Instant::now();
    manager.shutdown();
    assert!(started.elapsed() < secs(2), "{:?}", started.elapsed());
    assert!(!manager.is_running());
    assert!(manager.monitor_handle.is_none());
    assert!(!is_running(SCRIPT));
    assert!(eventually(|| !is_running("0.0156203")));
}

/// Issue #501: the monitor used to sleep forever once the child was
/// gone, leaking one thread per `AllSmi` lifecycle.
#[test]
fn shutdown_joins_the_monitor_thread() {
    let store = Arc::new(MetricsStore::new());
    let mut manager = manager("exit 1", &store);
    assert!(manager.config.monitor_interval_secs >= 5);
    manager.start().unwrap();
    assert!(manager.monitor_handle.is_some());

    let started = Instant::now();
    manager.shutdown();
    assert!(
        started.elapsed() < secs(1),
        "shutdown waited {:?} for the monitor",
        started.elapsed()
    );
    assert!(manager.monitor_handle.is_none(), "monitor was not joined");
    assert!(!manager.is_running());
}

#[test]
fn shutdown_does_not_wait_for_a_stuck_start() {
    let (entered_tx, entered) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let channels = Mutex::new((entered_tx, released));
    let mut manager = ProcessManager::with_command(
        HlsmiConfig::default(),
        Arc::new(MetricsStore::new()),
        Arc::new(move |_| {
            let channels = channels.lock().unwrap();
            channels.0.send(()).unwrap();
            let _ = channels.1.recv();
            Err(io::ErrorKind::NotFound.into())
        }),
    );
    manager.start().unwrap();
    entered.recv_timeout(secs(10)).unwrap();

    let started = Instant::now();
    manager.shutdown();
    assert!(started.elapsed() < MONITOR_JOIN_LIMIT + secs(1));
    assert!(!manager.is_running());
    drop(release);
}

#[test]
fn monitor_exits_when_marked_not_running() {
    let store = Arc::new(MetricsStore::new());
    let mut manager = manager("exit 1", &store);
    manager.start_monitor_thread().unwrap();
    let handle = manager.monitor_handle.take().unwrap();
    assert!(
        eventually(|| handle.is_finished()),
        "monitor kept running while stopped"
    );
    assert!(store.last_push().is_none());
}

#[test]
fn the_panic_hook_path_kills_the_child_without_blocking() {
    const MARKER: &str = "31.56204";
    let store = Arc::new(MetricsStore::new());
    let mut manager = manager("exec /bin/sleep 31.56204", &store);
    manager.start().unwrap();
    assert!(eventually(|| is_running(MARKER)));

    let slot = Arc::clone(&manager.slot);
    {
        let _held = lock(&slot);
        manager.kill_child_on_panic();
    }
    assert!(is_running(MARKER));
    manager.kill_child_on_panic();
    assert!(eventually(|| !is_running(MARKER)));
    // The panic may be caught, so the monitor stays free to start another.
    assert!(manager.is_running());
}
