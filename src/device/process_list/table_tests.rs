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

//! Tests for [`ProcessTable`] against real processes.

use super::*;
use crate::device::process_list::tests::{Sleeper, process};

#[test]
fn the_whole_table_is_read_every_fifth_time_or_after_fifteen_seconds() {
    let table = ProcessTable::default();
    let none = HashSet::new();
    let start = Instant::now();
    let full_at = |secs: u64| {
        let before = table.state.lock().unwrap().full_refreshes;
        table.system_rows(&none, start + Duration::from_secs(secs));
        table.state.lock().unwrap().full_refreshes > before
    };
    let fast: Vec<bool> = (0..7).map(full_at).collect();
    assert_eq!(fast, [true, false, false, false, false, true, false]);
    // Ten seconds apart, the age decides.
    let slow: Vec<bool> = [15, 25, 35, 45].into_iter().map(full_at).collect();
    assert_eq!(slow, [false, true, false, true]);
}

/// A process that exited is gone from the next list, and one that uses the GPU
/// is there with its metadata before the table is read again.
#[test]
fn exits_and_new_gpu_processes_do_not_wait_for_a_full_read() {
    let table = ProcessTable::default();
    let now = Instant::now();
    let find = |rows: &[ProcessInfo], pid| rows.iter().find(|row| row.pid == pid).cloned();
    let mut exits = Sleeper::spawn();
    let rows = table.system_rows(&HashSet::new(), now);
    assert!(find(&rows, exits.pid()).is_some());

    exits.stop();
    let on_gpu = Sleeper::spawn();
    let other = Sleeper::spawn();
    let rows = table.system_rows(&HashSet::from([on_gpu.pid()]), now);
    assert!(find(&rows, exits.pid()).is_none(), "it exited");
    let row = find(&rows, on_gpu.pid()).expect("a GPU process is listed at once");
    assert!(row.command.contains("sleep"), "{}", row.command);
    assert!(row.uses_gpu);
    assert!(find(&rows, other.pid()).is_none(), "seen by the full read");
    assert!(rows.is_sorted_by_key(|row| row.pid));
    assert_eq!(table.state.lock().unwrap().full_refreshes, 1);

    // The full read lists both, and the first is no longer on the GPU.
    let later = now + FULL_REFRESH_MAX_AGE;
    let rows = table.system_rows(&HashSet::from([other.pid()]), later);
    let row = find(&rows, on_gpu.pid()).expect("still running");
    assert_eq!((row.uses_gpu, row.device_uuid.as_str()), (false, ""));
    assert!(find(&rows, other.pid()).is_some_and(|row| row.uses_gpu));
    let rows = table.system_rows(&HashSet::new(), later);
    let row = find(&rows, other.pid()).expect("still running");
    assert_eq!((row.uses_gpu, row.device_uuid.as_str()), (false, ""));
}

/// A process whose parent exits gets a new parent, and its row follows at the
/// next full read.
#[test]
fn a_row_follows_its_process_to_a_new_parent() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    /// Kills the orphan, which is no child of the test that could be waited for.
    struct Orphan(libc::pid_t);
    impl Drop for Orphan {
        fn drop(&mut self) {
            // SAFETY: a signal to a process this test started.
            unsafe { libc::kill(self.0, libc::SIGKILL) };
        }
    }

    // The shell leaves when its standard input closes, its child stays.
    let mut shell = crate::utils::command::new_command("sh")
        .args(["-c", "sleep 600 </dev/null >/dev/null & echo $!; read _"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn sh");
    let mut line = String::new();
    BufReader::new(shell.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let pid: u32 = line.trim().parse().expect("a PID");
    let _orphan = Orphan(pid as libc::pid_t);

    let table = ProcessTable::default();
    let now = Instant::now();
    let parent_at = |now| {
        let rows = table.system_rows(&HashSet::new(), now);
        rows.iter().find(|row| row.pid == pid).expect("runs").ppid
    };
    assert_eq!(parent_at(now), shell.id());
    drop(shell.stdin.take());
    shell.wait().unwrap();
    assert_ne!(parent_at(now + FULL_REFRESH_MAX_AGE), shell.id());
}

/// A process first listed because it used the GPU stays listed when it lets go
/// of the GPU before the next full read.
#[test]
fn a_process_that_leaves_the_gpu_stays_listed() {
    let table = ProcessTable::default();
    let now = Instant::now();
    table.system_rows(&HashSet::new(), now);
    let child = Sleeper::spawn();
    let on_gpu = HashSet::from([child.pid()]);
    let row_when = |gpu_pids| {
        let rows = table.system_rows(gpu_pids, now);
        rows.into_iter().find(|row| row.pid == child.pid())
    };
    assert!(row_when(&on_gpu).is_some_and(|row| row.uses_gpu));
    assert!(row_when(&on_gpu).is_some_and(|row| row.uses_gpu));
    let row = row_when(&HashSet::new()).expect("still running");
    assert_eq!((row.uses_gpu, row.device_uuid.as_str()), (false, ""));
    assert!(row.command.contains("sleep"), "{}", row.command);
    assert_eq!(table.state.lock().unwrap().full_refreshes, 1);
}

/// A user name that could not be looked up when a process was first seen is
/// looked up again at the next full read.
#[test]
fn a_full_read_looks_up_the_user_again() {
    let table = ProcessTable::default();
    let now = Instant::now();
    let own = std::process::id();
    let user_in = |rows: Vec<ProcessInfo>| {
        let row = rows.into_iter().find(|row| row.pid == own);
        row.expect("this process").user
    };
    let user = user_in(table.system_rows(&HashSet::new(), now));
    let mut state = table.state.lock().unwrap();
    // What the row holds after a lookup that failed for the moment.
    state.rows.get_mut(&own).unwrap().user = "4294967294".to_string();
    drop(state);
    let later = now + FULL_REFRESH_MAX_AGE;
    assert_eq!(user_in(table.system_rows(&HashSet::new(), later)), user);
}

/// A process seen before its command line could be read is listed with its name
/// in brackets, and with the command line from the next full read on.
#[test]
fn a_full_read_completes_the_command_line() {
    let table = ProcessTable::default();
    let now = Instant::now();
    let own = std::process::id();
    let command_in = |rows: Vec<ProcessInfo>| {
        let row = rows.into_iter().find(|row| row.pid == own);
        row.expect("this process").command
    };
    let command = command_in(table.system_rows(&HashSet::new(), now));
    let mut state = table.state.lock().unwrap();
    let row = state.rows.get_mut(&own).unwrap();
    row.command = format!("[{}]", row.process_name);
    drop(state);
    let later = now + FULL_REFRESH_MAX_AGE;
    assert_eq!(
        command_in(table.system_rows(&HashSet::new(), later)),
        command
    );
}

/// A reader that matches process names gets the whole table every time.
#[test]
fn a_reader_that_needs_process_names_turns_sampling_off() {
    struct ByName;
    impl GpuReader for ByName {
        fn get_gpu_info(&self) -> Vec<crate::device::types::GpuInfo> {
            Vec::new()
        }
        fn get_process_info(&self) -> Vec<ProcessInfo> {
            vec![process(std::process::id(), "by-name", 1, true)]
        }
        fn includes_system_processes(&self) -> bool {
            true
        }
        fn gpu_processes_need_process_names(&self) -> bool {
            true
        }
    }
    let readers: Vec<Box<dyn GpuReader>> = vec![Box::new(ByName)];
    let table = ProcessTable::default();
    table.collect(&readers, ProcessScope::All);
    let child = Sleeper::spawn();
    let rows = table.collect(&readers, ProcessScope::All);
    assert!(rows.iter().any(|row| row.pid == child.pid()));
    assert_eq!(table.state.lock().unwrap().full_refreshes, 0);
}

/// Wall and CPU time of the process pass with 2000 extra processes, reading
/// the whole table every time and through [`ProcessTable`], over ten
/// collections: two full reads and eight samplings (issue #577).
///
/// ```text
/// cargo test --lib bench_process_table -- --ignored --nocapture
/// ```
#[cfg(target_os = "linux")]
#[test]
#[ignore = "measurement: run with --ignored --nocapture"]
fn bench_process_table() {
    struct ListsAll;
    impl GpuReader for ListsAll {
        fn get_gpu_info(&self) -> Vec<crate::device::types::GpuInfo> {
            Vec::new()
        }
        fn get_process_info(&self) -> Vec<ProcessInfo> {
            Vec::new()
        }
        fn includes_system_processes(&self) -> bool {
            true
        }
    }
    fn cpu_time() -> Duration {
        let stat = std::fs::read_to_string("/proc/thread-self/schedstat").unwrap();
        Duration::from_nanos(stat.split(' ').next().unwrap().parse().unwrap())
    }

    let _idle: Vec<Sleeper> = (0..2000).map(|_| Sleeper::spawn()).collect();
    let readers: Vec<Box<dyn GpuReader>> = vec![Box::new(ListsAll)];
    let table = ProcessTable::default();
    type Pass<'a> = &'a dyn Fn() -> Vec<ProcessInfo>;
    let full: Pass = &|| collect_process_rows_scoped(&readers, ProcessScope::All);
    let sampled: Pass = &|| table.collect(&readers, ProcessScope::All);
    for (name, pass) in [("whole table", full), ("sampled", sampled)] {
        pass();
        let mut wall: Vec<Duration> = Vec::new();
        let cpu = cpu_time();
        let mut rows = 0;
        for _ in 0..10 {
            let started = Instant::now();
            rows = pass().len();
            wall.push(started.elapsed());
        }
        let cpu = (cpu_time() - cpu) / 10;
        let mean = wall.iter().sum::<Duration>() / 10;
        wall.sort();
        println!(
            "{name}: {rows} rows, mean {mean:?}, median {:?}, CPU {cpu:?} per collection",
            wall[5]
        );
    }
}
