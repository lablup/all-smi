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

use std::io::{self, Read};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::utils::command::new_command;

/// Maximum bytes of stdout or stderr captured from a child process by
/// [`run_command_with_timeout`]. Output beyond this cap is truncated and
/// a suffix marker is appended so callers can see the truncation
/// happened. The limit protects against hostile or runaway child
/// processes (for example, a `dmesg` with millions of lines on a host
/// with loose kernel logging) from exhausting the parent's address
/// space.
///
/// 16 MiB is generous for every real all-smi caller — `nvidia-smi
/// --query-gpu=...`, `rocminfo`, `hl-smi -Q`, `lsmod`, `lspci -vv`,
/// and the gzipped `dmesg -T` on a freshly booted host all fit inside
/// 1 MiB. Anything approaching 16 MiB is already pathological and the
/// truncation is intentional.
pub const COMMAND_OUTPUT_CAP_BYTES: usize = 16 * 1024 * 1024;

/// Suffix appended to stdout / stderr when the cap is reached. Kept
/// verbatim so downstream parsers can detect truncation.
pub const OUTPUT_TRUNCATED_MARKER: &[u8] = b"\n[truncated by all-smi: output exceeded cap]\n";

/// How long the drain threads may keep reading once the child is gone.
///
/// Whatever the child wrote is already in the pipe by then, so EOF normally
/// follows at once. It does not when another process inherited the write end
/// and is still running; the wait is then given up and the bytes captured so
/// far are used.
const DRAIN_GRACE: Duration = Duration::from_millis(250);

/// How long a killed child may take to be reaped. A child inside a driver call
/// that cannot be interrupted dies only when that call returns, if ever.
const REAP_GRACE: Duration = Duration::from_millis(250);

/// How many unfinished runs of one command are tolerated before it is no
/// longer started. Each one holds up to two threads and two descriptors.
const MAX_UNFINISHED_RUNS: usize = 8;

/// Output captured so far; `None` once nobody wants it any more.
type Capture = Arc<Mutex<Option<Vec<u8>>>>;

/// Copy `reader` into `capture` until EOF, keeping at most `cap` bytes.
///
/// The truncation marker is appended the moment the cap is reached, so it is
/// present however the drain ends. Everything after that, and everything once
/// the capture has been taken, is read and thrown away: a process blocked on
/// a full pipe could never exit.
fn read_capped<R: Read>(mut reader: R, capture: &Mutex<Option<Vec<u8>>>, cap: usize) {
    const CHUNK: usize = 8 * 1024;
    let mut chunk = [0u8; CHUNK];
    let mut discarding = false;
    loop {
        let n = match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        if discarding {
            continue;
        }
        let mut capture = capture.lock().unwrap_or_else(|e| e.into_inner());
        let Some(buf) = capture.as_mut() else {
            discarding = true;
            continue;
        };
        let take = n.min(cap - buf.len());
        buf.extend_from_slice(&chunk[..take]);
        if buf.len() >= cap {
            buf.extend_from_slice(OUTPUT_TRUNCATED_MARKER);
            discarding = true;
        }
    }
}

/// A thread emptying one of the child's pipes while the child runs.
struct Drain {
    capture: Capture,
    /// Disconnects when the thread ends.
    done: Receiver<()>,
}

impl Drain {
    /// Wait up to `grace` for EOF, then take what was captured. The thread
    /// may still be running afterwards, which the returned receiver tells.
    fn finish(self, grace: Duration) -> (Vec<u8>, Receiver<()>) {
        let _ = self.done.recv_timeout(grace);
        let mut capture = self.capture.lock().unwrap_or_else(|e| e.into_inner());
        (capture.take().unwrap_or_default(), self.done)
    }
}

/// Start emptying `pipe` on its own thread.
fn spawn_drain<R: Read + Send + 'static>(pipe: Option<R>, cap: usize) -> io::Result<Drain> {
    let capture: Capture = Arc::new(Mutex::new(Some(Vec::new())));
    let (done_tx, done) = mpsc::channel();
    if let Some(pipe) = pipe {
        let capture = Arc::clone(&capture);
        std::thread::Builder::new()
            .name("all-smi-cmd-drain".to_string())
            .spawn(move || {
                // Dropped when the thread ends, which is the signal.
                let _done = done_tx;
                read_capped(pipe, &capture, cap);
            })?;
    }
    Ok(Drain { capture, done })
}

/// What a run left behind: a killed child the kernel has not released, or
/// drains whose pipe another process still holds open.
struct UnfinishedRun {
    label: String,
    child: Option<Child>,
    drains: Vec<Receiver<()>>,
}

impl UnfinishedRun {
    /// Reap the child and drop the drains that have ended, without waiting.
    /// Returns whether nothing is left.
    fn is_over(&mut self) -> bool {
        self.drains
            .retain(|done| matches!(done.try_recv(), Err(TryRecvError::Empty)));
        if let Some(child) = &mut self.child
            && !matches!(child.try_wait(), Ok(None))
        {
            self.child = None;
        }
        self.child.is_none() && self.drains.is_empty()
    }
}

/// Only non-blocking calls are made while this is locked.
static UNFINISHED_RUNS: Mutex<Vec<UnfinishedRun>> = Mutex::new(Vec::new());

/// Clear the runs that have ended since, and refuse to start `label` again
/// when too many of its earlier ones have not.
///
/// Callers running the same command at the same time can pass together, so the
/// limit can be exceeded by the number of concurrent callers.
pub(crate) fn check_unfinished_runs(label: &str) -> io::Result<()> {
    let mut runs = UNFINISHED_RUNS.lock().unwrap_or_else(|e| e.into_inner());
    runs.retain_mut(|run| !run.is_over());
    if runs.iter().filter(|run| run.label == label).count() < MAX_UNFINISHED_RUNS {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("Command '{label}' not started: {MAX_UNFINISHED_RUNS} earlier runs have not ended"),
    ))
}

/// Collect the output of a run whose child is gone, giving all drains one
/// shared [`DRAIN_GRACE`], and remember whatever has not ended by then.
fn settle(label: &str, child: Option<Child>, drains: Vec<Drain>) -> Vec<Vec<u8>> {
    let deadline = Instant::now() + DRAIN_GRACE;
    let (outputs, drains) = drains
        .into_iter()
        .map(|drain| drain.finish(deadline.saturating_duration_since(Instant::now())))
        .unzip();
    remember_unfinished(label, child, drains);
    outputs
}

/// Count what a run left behind against `label` until it is gone.
fn remember_unfinished(label: &str, child: Option<Child>, drains: Vec<Receiver<()>>) {
    let mut run = UnfinishedRun {
        label: label.to_string(),
        child,
        drains,
    };
    if !run.is_over() {
        tracing::debug!("'{label}' left a process or an open output pipe behind");
        UNFINISHED_RUNS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(run);
    }
}

/// End a long-running run whose child leads its own process group. `child` is
/// `None` when it was reaped elsewhere, as its PID must not be signalled then.
///
/// `drains` disconnect when the threads reading the child's output end.
/// Returns after [`REAP_GRACE`] at the latest; a child or a drain that is
/// still there then is remembered, and [`check_unfinished_runs`] counts it.
#[cfg(target_os = "linux")]
pub(crate) fn stop_run(label: &str, child: Option<Child>, drains: Vec<Receiver<()>>) {
    remember_unfinished(label, child.and_then(kill_tree_and_reap), drains);
}

/// Kill a child that has not been reaped, with everything in its process
/// group, and reap it. Returns the child if it has not died in time.
///
/// The group is signalled first: once the child is reaped its PID, and with
/// it the group ID, may belong to an unrelated process.
fn kill_tree_and_reap(mut child: Child) -> Option<Child> {
    #[cfg(unix)]
    if let Ok(pgid) = libc::pid_t::try_from(child.id()) {
        // SAFETY: `killpg` takes plain integers. The child leads the group
        // `pgid` (`process_group(0)` at spawn) and is unreaped, so the ID
        // cannot have been reused.
        unsafe {
            libc::killpg(pgid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    reap_within(child, REAP_GRACE)
}

/// Reap `child`, or hand it back when it is still there after `grace`.
fn reap_within(mut child: Child, grace: Duration) -> Option<Child> {
    let deadline = Instant::now() + grace;
    while matches!(child.try_wait(), Ok(None)) {
        if Instant::now() >= deadline {
            return Some(child);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    None
}

/// Execute a command with a timeout.
/// Returns Ok(Output) if the command completes within the timeout,
/// Err if timeout occurs or command fails to start.
///
/// See [`run_prepared_with_timeout`] for how the child is run. Its label is the
/// command with the first argument, so that a subcommand that hangs does not
/// stop the other ones of the same tool.
pub fn run_command_with_timeout(
    command: &str,
    args: &[&str],
    timeout: Duration,
) -> io::Result<Output> {
    let mut cmd = new_command(command);
    cmd.args(args);
    let label = match args.first() {
        Some(subcommand) => format!("{command} {subcommand}"),
        None => command.to_string(),
    };
    run_prepared_with_timeout(cmd, &label, timeout)
}

/// Run a prepared `cmd` (built with [`new_command`]) under a timeout, for
/// callers that need more than arguments, such as environment variables.
/// `label` names the command in the timeout error.
///
/// - stdin is closed and both output pipes are emptied while the child runs,
///   so the amount of output never decides whether it finishes. Each stream
///   is capped at [`COMMAND_OUTPUT_CAP_BYTES`]; what follows is discarded and
///   [`OUTPUT_TRUNCATED_MARKER`] appended.
/// - On timeout the child is killed and reaped and the error is `TimedOut`.
///   On Unix the child leads its own process group and the whole group is
///   killed. That also takes it out of the terminal's foreground group, so
///   `cmd` must not be a program that prompts on the terminal.
/// - A process that outlives the child while holding its output pipe delays
///   the return by at most [`DRAIN_GRACE`], and a child that does not die when
///   killed by [`REAP_GRACE`]. Such runs are remembered, and once
///   [`MAX_UNFINISHED_RUNS`] of one `label` have not ended, further ones fail
///   with `TimedOut` without starting the command.
pub fn run_prepared_with_timeout(
    cmd: Command,
    label: &str,
    timeout: Duration,
) -> io::Result<Output> {
    run_prepared_capped(cmd, label, timeout, COMMAND_OUTPUT_CAP_BYTES)
}

/// [`run_prepared_with_timeout`] with the output cap as a parameter, so tests
/// can use a small one.
fn run_prepared_capped(
    mut cmd: Command,
    label: &str,
    timeout: Duration,
    cap: usize,
) -> io::Result<Output> {
    const POLL_INTERVAL: Duration = Duration::from_millis(10);

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    check_unfinished_runs(label)?;
    let mut child = cmd.spawn()?;
    let start = Instant::now();

    let mut drains = Vec::with_capacity(2);
    for drain in [
        spawn_drain(child.stdout.take(), cap),
        spawn_drain(child.stderr.take(), cap),
    ] {
        match drain {
            Ok(drain) => drains.push(drain),
            Err(e) => {
                settle(label, kill_tree_and_reap(child), drains);
                return Err(e);
            }
        }
    }

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut outputs = settle(label, None, drains).into_iter();
                return Ok(Output {
                    status,
                    stdout: outputs.next().unwrap_or_default(),
                    stderr: outputs.next().unwrap_or_default(),
                });
            }
            Ok(None) if start.elapsed() >= timeout => {
                settle(label, kill_tree_and_reap(child), drains);
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("Command '{label}' timed out after {timeout:?}"),
                ));
            }
            Ok(None) => std::thread::sleep(POLL_INTERVAL),
            Err(e) => {
                // On Unix this means the child has been reaped elsewhere, so
                // its PID may belong to another process and is not signalled.
                #[cfg(not(unix))]
                let _ = child.kill();
                settle(label, None, drains);
                return Err(e);
            }
        }
    }
}

/// Execute a command with a short timeout suitable for container environments.
/// Default timeout is 1 second for fast failure in containers.
pub fn run_command_fast_fail(command: &str, args: &[&str]) -> io::Result<Output> {
    // Check if we're in a container environment
    let timeout = if is_container_environment() {
        Duration::from_millis(500) // Very short timeout in containers
    } else {
        Duration::from_secs(2) // Normal timeout for bare metal
    };

    run_command_with_timeout(command, args, timeout)
}

/// Detect if we're running in a container environment.
///
/// The answer cannot change while the process runs, so it is computed once.
fn is_container_environment() -> bool {
    static IN_CONTAINER: OnceLock<bool> = OnceLock::new();
    *IN_CONTAINER.get_or_init(|| {
        std::path::Path::new("/.dockerenv").exists()
            || std::path::Path::new("/run/.containerenv").exists()
            || std::env::var("KUBERNETES_SERVICE_HOST").is_ok()
            || std::env::var("CONTAINER_RUNTIME").is_ok()
            || check_cgroup_container()
    })
}

/// Check cgroup for container indicators
fn check_cgroup_container() -> bool {
    if let Ok(contents) = std::fs::read_to_string("/proc/self/cgroup") {
        contents.contains("/docker/")
            || contents.contains("/lxc/")
            || contents.contains("/kubepods/")
            || contents.contains("/containerd/")
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Unix programs are named by absolute path: other tests in this binary
    // change `PATH` while these run.

    const MIB: usize = 1024 * 1024;

    /// A child that writes exactly 1 MiB to stdout and exits.
    ///
    /// The returned file, when there is one, must outlive the child.
    fn one_mib_writer() -> (Command, Option<tempfile::NamedTempFile>) {
        #[cfg(unix)]
        {
            let mut cmd = new_command("/usr/bin/head");
            cmd.args(["-c", "1048576", "/dev/zero"]);
            (cmd, None)
        }
        #[cfg(windows)]
        {
            use std::io::Write;
            let mut file = tempfile::NamedTempFile::new().expect("temp file");
            file.write_all(&vec![b'a'; MIB]).expect("fill temp file");
            file.flush().expect("flush temp file");
            let mut cmd = new_command("cmd");
            cmd.args(["/C", "type"]).arg(file.path());
            (cmd, Some(file))
        }
    }

    // A child that writes lines forever. `for /L` with a step of 0 never
    // reaches its end value.
    #[cfg(unix)]
    const ENDLESS: (&str, &[&str]) = ("/usr/bin/yes", &["hello"]);
    #[cfg(windows)]
    const ENDLESS: (&str, &[&str]) = (
        "cmd",
        &[
            "/C", "for", "/L", "%i", "in", "(0,0,1)", "do", "@echo", "hello",
        ],
    );

    #[cfg(unix)]
    const SMALL: (&str, &[&str]) = ("/usr/bin/printf", &["hello"]);
    #[cfg(windows)]
    const SMALL: (&str, &[&str]) = ("cmd", &["/C", "echo", "hello"]);

    #[test]
    fn large_output_is_returned_not_timed_out() {
        let (cmd, _file) = one_mib_writer();
        let output = run_prepared_with_timeout(cmd, "1 MiB writer", Duration::from_secs(5))
            .expect("a child that fills the pipe must still finish");
        assert!(output.status.success());
        assert_eq!(output.stdout.len(), MIB);
    }

    #[test]
    fn output_past_cap_is_truncated_with_marker() {
        const CAP: usize = 4096;
        let (cmd, _file) = one_mib_writer();
        let output = run_prepared_capped(cmd, "1 MiB writer", Duration::from_secs(5), CAP)
            .expect("output past the cap is discarded, not left in the pipe");
        assert!(output.status.success());
        assert_eq!(output.stdout.len(), CAP + OUTPUT_TRUNCATED_MARKER.len());
        assert!(output.stdout.ends_with(OUTPUT_TRUNCATED_MARKER));
    }

    #[test]
    fn output_cap_truncates_hostile_stdout() {
        // The child streams far past the cap and never exits, so the call
        // must end at the timeout rather than wait for EOF.
        let (command, args) = ENDLESS;
        let started = Instant::now();
        let error = run_command_with_timeout(command, args, Duration::from_millis(150))
            .expect_err("an endless child must time out");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn output_cap_leaves_small_outputs_alone() {
        let (command, args) = SMALL;
        let output = run_command_with_timeout(command, args, Duration::from_secs(5))
            .expect("a short command must succeed");
        assert_eq!(output.stdout.trim_ascii_end(), b"hello");
        assert!(output.stderr.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn stderr_and_stdout_are_drained_together() {
        let script = "/usr/bin/head -c 204800 /dev/zero >&2; /usr/bin/head -c 204800 /dev/zero";
        let output = run_command_with_timeout("/bin/sh", &["-c", script], Duration::from_secs(5))
            .expect("neither pipe may block the child");
        assert_eq!(output.stderr.len(), 204_800);
        assert_eq!(output.stdout.len(), 204_800);
    }

    /// Whether `pid` still runs. A killed process that its new parent has not
    /// reaped yet (or never reaps, as PID 1 of some containers) counts as gone.
    #[cfg(unix)]
    fn is_running(pid: i32) -> bool {
        // SAFETY: signal 0 only checks that the process exists.
        if unsafe { libc::kill(pid, 0) } != 0 {
            return false;
        }
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        !stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z'))
    }

    #[cfg(unix)]
    #[test]
    fn timeout_returns_when_grandchild_holds_pipe() {
        let dir = tempfile::tempdir().expect("temp dir");
        let pid_file = dir.path().join("pid");
        let script = format!(
            "/bin/sleep 30 & echo $! > '{}'; /bin/sleep 30",
            pid_file.display()
        );

        // A loaded machine may not get as far as writing the PID in 200 ms;
        // only then is a longer timeout tried.
        let grandchild = [200, 1000, 4000]
            .into_iter()
            .find_map(|millis| {
                let timeout = Duration::from_millis(millis);
                let started = Instant::now();
                let error = run_command_with_timeout("/bin/sh", &["-c", &script], timeout)
                    .expect_err("the child sleeps past the timeout");
                assert_eq!(error.kind(), io::ErrorKind::TimedOut);
                assert!(
                    started.elapsed() < timeout + Duration::from_millis(1800),
                    "returned after {:?}",
                    started.elapsed()
                );
                let pid = std::fs::read_to_string(&pid_file).ok()?;
                pid.trim().parse::<i32>().ok()
            })
            .expect("the script never recorded its background process");

        let deadline = Instant::now() + Duration::from_secs(2);
        while is_running(grandchild) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let survived = is_running(grandchild);
        if survived {
            // SAFETY: `grandchild` is the `sleep` this test started.
            unsafe { libc::kill(grandchild, libc::SIGKILL) };
        }
        assert!(
            !survived,
            "background process {grandchild} outlived the timeout"
        );
    }

    #[cfg(unix)]
    #[test]
    fn success_with_a_pipe_held_open_returns_the_captured_bytes() {
        // The child exits at once; the process it left behind keeps the
        // write ends open for longer than the drain grace.
        let started = Instant::now();
        let output = run_command_with_timeout(
            "/bin/sh",
            &["-c", "printf hello; printf oops >&2; /bin/sleep 5 &"],
            Duration::from_secs(4),
        )
        .expect("the child itself exited");
        assert!(output.status.success());
        assert_eq!(output.stdout, b"hello");
        assert_eq!(output.stderr, b"oops");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "waited {:?} for a process that was not the child",
            started.elapsed()
        );
    }

    #[test]
    fn a_taken_capture_buffers_nothing_more() {
        /// Yields one chunk per message and EOF once the sender is gone.
        struct Chunks(Receiver<&'static [u8]>);
        impl Read for Chunks {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                let chunk = self.0.recv().unwrap_or_default();
                out[..chunk.len()].copy_from_slice(chunk);
                Ok(chunk.len())
            }
        }

        let (tx, rx) = mpsc::channel();
        let drain = spawn_drain(Some(Chunks(rx)), 1024).unwrap();
        let capture = Arc::clone(&drain.capture);
        tx.send(&b"early"[..]).unwrap();
        let (output, done) = drain.finish(Duration::from_millis(200));
        assert_eq!(output, b"early");

        tx.send(&b"late"[..]).unwrap();
        drop(tx);
        let ended = done.recv_timeout(Duration::from_secs(5));
        assert_eq!(ended, Err(mpsc::RecvTimeoutError::Disconnected));
        assert!(capture.lock().unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn reaping_gives_up_on_a_child_that_does_not_die() {
        let child = new_command("/bin/sleep").arg("30").spawn().unwrap();
        let started = Instant::now();
        let survivor = reap_within(child, Duration::from_millis(100));
        let waited = started.elapsed();

        let mut child = survivor.expect("the child is still running");
        assert!(waited < Duration::from_secs(2), "waited {waited:?}");
        child.kill().unwrap();
        assert!(reap_within(child, Duration::from_secs(5)).is_none());
    }

    /// Runs whose descendants keep the pipe open until `gate` exists.
    #[cfg(unix)]
    fn run_leaving_a_descendant(label: &str, gate: &std::path::Path) -> io::Result<Output> {
        // Gives up on its own after a minute, should the test die early.
        let script = format!(
            "(n=0; while [ ! -e '{}' ] && [ $n -lt 600 ]; do /bin/sleep 0.1; n=$((n+1)); done) &",
            gate.display()
        );
        let mut cmd = new_command("/bin/sh");
        cmd.args(["-c", &script]);
        run_prepared_with_timeout(cmd, label, Duration::from_secs(20))
    }

    #[cfg(unix)]
    #[test]
    fn a_command_with_too_many_unfinished_runs_is_refused_until_they_end() {
        const LABEL: &str = "test: leaves descendants";
        let dir = tempfile::tempdir().unwrap();
        let gate = dir.path().join("gate");

        // At the same time, so concurrent bookkeeping is covered as well.
        std::thread::scope(|scope| {
            for _ in 0..MAX_UNFINISHED_RUNS {
                scope.spawn(|| run_leaving_a_descendant(LABEL, &gate).expect("within the limit"));
            }
        });

        let refused = run_leaving_a_descendant(LABEL, &gate).expect_err("past the limit");
        assert_eq!(refused.kind(), io::ErrorKind::TimedOut);
        assert!(refused.to_string().contains("not started"), "{refused}");

        let (command, args) = SMALL;
        run_command_with_timeout(command, args, Duration::from_secs(5))
            .expect("another command is not affected");

        std::fs::write(&gate, "").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while let Err(error) = run_leaving_a_descendant(LABEL, &gate) {
            assert!(Instant::now() < deadline, "still refused: {error}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[cfg(unix)]
    #[test]
    fn unfinished_runs_are_counted_per_subcommand() {
        // `sh` stands in for a tool, its flag for the subcommand.
        let leave = "/bin/sleep 2 &";
        std::thread::scope(|scope| {
            for _ in 0..MAX_UNFINISHED_RUNS {
                scope.spawn(|| {
                    run_command_with_timeout("/bin/sh", &["-ec", leave], Duration::from_secs(20))
                });
            }
        });
        let run = |flag| run_command_with_timeout("/bin/sh", &[flag, ":"], Duration::from_secs(5));
        assert!(run("-ec").is_err(), "past the limit");
        run("-uc").expect("another subcommand is not affected");
    }

    #[test]
    fn container_check_is_stable() {
        assert_eq!(is_container_environment(), is_container_environment());
    }
}
