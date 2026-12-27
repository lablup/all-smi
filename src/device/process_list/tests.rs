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

use super::*;

#[test]
fn memory_percent_is_zero_when_total_is_unknown() {
    assert_eq!(memory_percent(1024, 0), 0.0);
    assert_eq!(memory_percent(512, 2048), 25.0);
}

pub(in crate::device::process_list) fn process(
    pid: u32,
    device_uuid: &str,
    used_memory: u64,
    uses_gpu: bool,
) -> ProcessInfo {
    ProcessInfo {
        device_id: 0,
        device_uuid: device_uuid.to_string(),
        pid,
        process_name: format!("proc-{pid}"),
        used_memory,
        cpu_percent: 1.0,
        memory_percent: 1.0,
        memory_rss: 1024,
        memory_vms: 2048,
        user: "user".to_string(),
        state: "S".to_string(),
        start_time: "0".to_string(),
        cpu_time: 0,
        command: "cmd".to_string(),
        ppid: 1,
        threads: 1,
        uses_gpu,
        priority: 0,
        nice_value: 0,
        gpu_utilization: 0.0,
    }
}

#[test]
fn multi_gpu_pid_preserved_as_multiple_rows() {
    let all_processes = vec![process(123, "GPU", 0, true)];
    let gpu_processes = vec![
        process(123, "GPU-A", 1024, true),
        process(123, "GPU-B", 2048, true),
    ];

    let merged = merge_gpu_processes(all_processes, gpu_processes);

    assert_eq!(merged.len(), 2);
    assert!(
        merged
            .iter()
            .any(|p| p.pid == 123 && p.device_uuid == "GPU-A" && p.used_memory == 1024)
    );
    assert!(
        merged
            .iter()
            .any(|p| p.pid == 123 && p.device_uuid == "GPU-B" && p.used_memory == 2048)
    );
}

#[test]
fn duplicate_same_pid_device_coalesced() {
    let all_processes = vec![process(123, "GPU", 0, true)];
    let mut gpu_a_low = process(123, "GPU-A", 1024, true);
    gpu_a_low.gpu_utilization = 10.0;
    let mut gpu_a_high = process(123, "GPU-A", 2048, true);
    gpu_a_high.gpu_utilization = 20.0;

    let merged = merge_gpu_processes(all_processes, vec![gpu_a_low, gpu_a_high]);

    assert_eq!(merged.len(), 1);
    let row = &merged[0];
    assert_eq!(row.device_uuid, "GPU-A");
    assert_eq!(row.used_memory, 2048);
    assert_eq!(row.gpu_utilization, 20.0);
}

#[test]
fn non_gpu_processes_preserved() {
    let non_gpu = process(999, "", 0, false);
    let merged = merge_gpu_processes(vec![non_gpu.clone()], Vec::new());

    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].pid, 999);
    assert!(!merged[0].uses_gpu);
}

#[test]
fn gpu_row_without_baseline_process_still_emitted() {
    let orphan_gpu = process(777, "GPU-ORPHAN", 4096, true);
    let merged = merge_gpu_processes(Vec::new(), vec![orphan_gpu.clone()]);

    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].pid, 777);
    assert_eq!(merged[0].device_uuid, "GPU-ORPHAN");
    assert_eq!(merged[0].used_memory, 4096);
}

/// Issue #504: baseline rows are moved, not cloned, and the result is the
/// same rows in the same order as before.
#[test]
fn merge_keeps_every_baseline_row_and_splits_multi_device_pids() {
    let mut all_processes: Vec<ProcessInfo> = (1..=1000)
        .map(|pid| {
            let mut row = process(pid, "", 0, false);
            row.command = format!("worker --id {pid}");
            row
        })
        .collect();
    all_processes.reverse();
    let gpu_processes = vec![
        process(10, "GPU-A", 100, true),
        process(10, "GPU-B", 200, true),
        process(500, "GPU-A", 300, true),
    ];

    let merged = merge_gpu_processes(all_processes, gpu_processes);

    // 998 baseline-only rows (PIDs 10 and 500 have GPU rows) plus three GPU
    // rows, PID 10 once per device.
    assert_eq!(merged.len(), 1001);
    let keys: Vec<(u32, &str)> = merged
        .iter()
        .map(|row| (row.pid, row.device_uuid.as_str()))
        .collect();
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(keys, sorted, "rows stay ordered by (pid, device_uuid)");
    assert_eq!(
        keys.iter()
            .filter(|(pid, _)| *pid == 10)
            .collect::<Vec<_>>(),
        vec![&(10, "GPU-A"), &(10, "GPU-B")]
    );
    for row in &merged {
        assert_eq!(row.command, format!("worker --id {}", row.pid));
        match (row.pid, row.device_uuid.as_str()) {
            (10, "GPU-A") => assert_eq!(row.used_memory, 100),
            (10, "GPU-B") => assert_eq!(row.used_memory, 200),
            (500, "GPU-A") => assert_eq!(row.used_memory, 300),
            (_, uuid) => {
                assert_eq!(uuid, "");
                assert!(!row.uses_gpu);
            }
        }
    }
}

#[test]
fn process_row_refresh_kind_reads_only_what_rows_use() {
    let kind = process_row_refresh_kind();
    assert!(kind.cpu());
    assert!(kind.memory());
    assert!(!kind.tasks());
    assert!(!kind.disk_usage());
    assert_eq!(kind.user(), UpdateKind::OnlyIfNotSet);
    assert_eq!(kind.cmd(), UpdateKind::OnlyIfNotSet);
    assert_eq!(kind.exe(), UpdateKind::Never);
    assert_eq!(kind.environ(), UpdateKind::Never);
    assert_eq!(kind.cwd(), UpdateKind::Never);
    assert_eq!(kind.root(), UpdateKind::Never);
}

/// Issue #504: with the shared refresh kind a child's row carries its full
/// command line (the TUI kind had no `cmd` and showed `[sleep]`), and no row
/// is a userland thread (`everything()` turned tasks on).
#[cfg(target_os = "linux")]
#[test]
fn process_rows_have_full_commands_and_no_thread_rows() {
    use std::sync::mpsc;
    use sysinfo::ProcessesToUpdate;

    struct KillOnDrop(std::process::Child);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let child = KillOnDrop(
        crate::utils::command::new_command("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep"),
    );
    let child_pid = child.0.id();

    let (tid_tx, tid_rx) = mpsc::channel();
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let helper = std::thread::spawn(move || {
        // SAFETY: `gettid` has no preconditions.
        let tid = unsafe { libc::gettid() } as u32;
        tid_tx.send(tid).unwrap();
        let _ = stop_rx.recv();
    });
    let helper_tid = tid_rx.recv().unwrap();

    let mut system = crate::utils::system::new_system();
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, process_row_refresh_kind());
    let rows = get_all_processes(&system, &HashSet::new());

    stop_tx.send(()).unwrap();
    helper.join().unwrap();

    let child_row = rows
        .iter()
        .find(|row| row.pid == child_pid)
        .expect("child row");
    assert_eq!(child_row.command, "sleep 30");
    assert!(
        rows.iter().all(|row| row.pid != helper_tid),
        "thread {helper_tid} must not be a process row"
    );
    assert!(rows.iter().any(|row| row.pid == std::process::id()));

    // `rows_for_pids` builds the same row for just the requested PIDs.
    let only = rows_for_pids(&system, &HashSet::from([child_pid, helper_tid]));
    assert_eq!(only.len(), 1);
    assert_eq!(only[0].pid, child_pid);
    assert_eq!(only[0].command, "sleep 30");
    assert!(only[0].uses_gpu);
}

/// A reader whose `get_process_info` returns fixed rows (issue #505).
struct FakeReader {
    rows: Vec<ProcessInfo>,
    system_list: bool,
}

impl crate::device::traits::GpuReader for FakeReader {
    fn get_gpu_info(&self) -> Vec<crate::device::types::GpuInfo> {
        Vec::new()
    }

    fn get_process_info(&self) -> Vec<ProcessInfo> {
        self.rows.clone()
    }

    fn includes_system_processes(&self) -> bool {
        self.system_list
    }
}

fn fake(rows: Vec<ProcessInfo>, system_list: bool) -> Box<dyn crate::device::traits::GpuReader> {
    Box::new(FakeReader { rows, system_list })
}

/// The `all` scope with the whole-system pass replaced by `baseline`.
fn collect_all_rows(
    readers: &[Box<dyn crate::device::traits::GpuReader>],
    baseline: impl FnOnce(&HashSet<u32>) -> Vec<ProcessInfo>,
) -> Vec<ProcessInfo> {
    collect::collect_process_rows_scoped_with(readers, ProcessScope::All, baseline, |_| {
        panic!("the pass limited to GPU PIDs must not run in the all scope")
    })
}

fn baseline_rows() -> Vec<ProcessInfo> {
    [10, 20, 30]
        .into_iter()
        .map(|pid| process(pid, "", 0, false))
        .collect()
}

fn keys(rows: &[ProcessInfo]) -> Vec<(u32, String, bool)> {
    rows.iter()
        .map(|r| (r.pid, r.device_uuid.clone(), r.uses_gpu))
        .collect()
}

#[test]
fn collect_rows_dedups_two_system_list_readers() {
    let readers = vec![
        fake(
            merge_gpu_processes(baseline_rows(), vec![process(10, "uuid-a", 100, true)]),
            true,
        ),
        fake(
            merge_gpu_processes(
                baseline_rows(),
                vec![
                    process(20, "uuid-b", 200, true),
                    process(10, "uuid-b", 300, true),
                ],
            ),
            true,
        ),
    ];
    let mut calls = 0;
    let rows = collect_all_rows(&readers, |pids| {
        calls += 1;
        assert_eq!(pids, &HashSet::from([10, 20]));
        baseline_rows()
    });

    assert_eq!(calls, 1);
    assert_eq!(
        keys(&rows),
        vec![
            (10, "uuid-a".to_string(), true),
            (10, "uuid-b".to_string(), true),
            (20, "uuid-b".to_string(), true),
            (30, String::new(), false),
        ]
    );
    let memory: Vec<u64> = rows.iter().map(|r| r.used_memory).collect();
    assert_eq!(memory, vec![100, 300, 200, 0]);
}

#[test]
fn collect_rows_has_no_baseline_row_for_gpu_only_reader_pid() {
    let readers = vec![
        fake(
            merge_gpu_processes(baseline_rows(), vec![process(10, "uuid-a", 100, true)]),
            true,
        ),
        fake(vec![process(20, "npu-0", 50, true)], false),
    ];
    let mut calls = 0;
    let rows = collect_all_rows(&readers, |_| {
        calls += 1;
        baseline_rows()
    });

    assert_eq!(calls, 1);
    assert!(
        !rows.iter().any(|r| r.pid == 20 && !r.uses_gpu),
        "PID 20 has a GPU row, so it must not also have a baseline row"
    );
    assert_eq!(
        keys(&rows),
        vec![
            (10, "uuid-a".to_string(), true),
            (20, "npu-0".to_string(), true),
            (30, String::new(), false),
        ]
    );
    // The baseline enriches the GPU-only reader's row.
    assert_eq!(rows[1].process_name, "proc-20");
}

#[test]
fn collect_rows_without_system_list_reader_is_deduped_gpu_union() {
    let readers = vec![
        fake(
            vec![
                process(10, "npu-0", 100, true),
                process(11, "npu-1", 10, true),
            ],
            false,
        ),
        fake(
            vec![
                process(10, "npu-0", 150, true),
                process(12, "gpu-0", 20, true),
            ],
            false,
        ),
    ];
    let mut calls = 0;
    let rows = collect_all_rows(&readers, |_| {
        calls += 1;
        Vec::new()
    });

    assert_eq!(calls, 0);
    assert_eq!(
        keys(&rows),
        vec![
            (10, "npu-0".to_string(), true),
            (11, "npu-1".to_string(), true),
            (12, "gpu-0".to_string(), true),
        ]
    );
    assert_eq!(rows[0].used_memory, 150);
}

#[test]
fn collect_rows_skips_system_pass_for_gpu_only_readers() {
    let readers = vec![fake(vec![process(10, "npu-0", 100, true)], false)];
    let before = crate::utils::system::global_system_calls_on_this_thread();
    let rows = collect_process_rows(&readers);
    assert_eq!(
        crate::utils::system::global_system_calls_on_this_thread(),
        before
    );
    assert_eq!(rows.len(), 1);
}

#[test]
fn collect_rows_runs_one_system_pass_for_system_list_readers() {
    let readers = vec![fake(Vec::new(), true), fake(Vec::new(), true)];
    let before = crate::utils::system::global_system_calls_on_this_thread();
    let rows = collect_process_rows(&readers);
    assert_eq!(
        crate::utils::system::global_system_calls_on_this_thread(),
        before + 1
    );
    assert!(rows.iter().any(|r| r.pid == std::process::id()));
}

/// The `gpu` scope returns accelerator rows only, still with the metadata of
/// their process, and never runs the whole-system pass (issue #566).
#[test]
fn gpu_scope_lists_gpu_processes_without_a_system_pass() {
    let readers = vec![
        fake(
            merge_gpu_processes(baseline_rows(), vec![process(10, "uuid-a", 100, true)]),
            true,
        ),
        fake(vec![process(20, "npu-0", 50, true)], false),
    ];
    let rows = collect::collect_process_rows_scoped_with(
        &readers,
        ProcessScope::Gpu,
        |_| panic!("the whole-system pass must not run in the gpu scope"),
        |pids| {
            assert_eq!(pids, &HashSet::from([10, 20]));
            let mut row = process(10, "GPU", 0, true);
            row.user = "alice".to_string();
            vec![row]
        },
    );

    assert_eq!(
        keys(&rows),
        vec![
            (10, "uuid-a".to_string(), true),
            (20, "npu-0".to_string(), true),
        ]
    );
    assert_eq!(rows[0].user, "alice");
    assert_eq!(rows[0].used_memory, 100);
}

/// The same through the real process table: this process is on the GPU, the
/// child is not, and only the `all` scope reports the child.
#[test]
fn scope_decides_whether_other_processes_are_reported() {
    let mut own = process(std::process::id(), "uuid-a", 100, true);
    own.process_name.clear();
    own.command.clear();
    let readers = vec![fake(vec![own], true)];

    let gpu = collect_process_rows_scoped(&readers, ProcessScope::Gpu);
    assert_eq!(
        keys(&gpu),
        vec![(std::process::id(), "uuid-a".to_string(), true)]
    );
    assert!(!gpu[0].command.is_empty(), "metadata is filled in");
    assert_eq!(gpu[0].used_memory, 100);

    let all = collect_process_rows_scoped(&readers, ProcessScope::All);
    assert!(all.iter().any(|row| !row.uses_gpu));
    assert!(all.iter().any(|row| row.pid == std::process::id()));
}

/// A reader that recognises GPU processes by name in the shared table finds
/// them in the `gpu` scope too, where no whole-system pass fills the table,
/// and their CPU usage covers the time between two collections.
#[cfg(unix)]
#[test]
fn gpu_scope_reads_process_names_for_a_reader_that_needs_them() {
    use std::time::Duration;

    struct KillOnDrop(std::process::Child);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Reports `0` when the shared table holds it.
    struct ByName(u32);
    impl crate::device::traits::GpuReader for ByName {
        fn get_gpu_info(&self) -> Vec<crate::device::types::GpuInfo> {
            Vec::new()
        }
        fn get_process_info(&self) -> Vec<ProcessInfo> {
            crate::utils::system::with_global_system(|system| {
                system
                    .process(Pid::from_u32(self.0))
                    .map(|p| process(p.pid().as_u32(), "by-name", 0, true))
                    .into_iter()
                    .collect()
            })
        }
        fn includes_system_processes(&self) -> bool {
            true
        }
        fn gpu_processes_need_process_names(&self) -> bool {
            true
        }
    }

    // A process started here, so that a whole-system pass of a test running
    // in parallel has not put it in the table already. It keeps a CPU busy.
    let child = KillOnDrop(
        crate::utils::command::new_command("sh")
            .args(["-c", "while :; do :; done"])
            .spawn()
            .expect("spawn sh"),
    );
    let pid = child.0.id();
    let readers: Vec<Box<dyn crate::device::traits::GpuReader>> = vec![Box::new(ByName(pid))];

    let rows = collect_process_rows_scoped(&readers, ProcessScope::Gpu);
    assert_eq!(keys(&rows), vec![(pid, "by-name".to_string(), true)]);
    assert!(rows[0].command.contains("while"), "{}", rows[0].command);

    // Parallel tests refresh the same table and shorten the measured time, and
    // the host may be loaded, so take the best of a few collections.
    let mut best: f64 = 0.0;
    for _ in 0..10 {
        std::thread::sleep(Duration::from_millis(250));
        let rows = collect_process_rows_scoped(&readers, ProcessScope::Gpu);
        best = best.max(rows[0].cpu_percent);
        if best > 15.0 {
            break;
        }
    }
    assert!(best > 15.0, "a busy process shows {best}% CPU");
}

#[test]
fn command_policy_changes_only_the_command() {
    let rows = |commands: &[&str]| -> Vec<ProcessInfo> {
        commands
            .iter()
            .map(|command| {
                let mut row = process(1, "uuid-a", 1, true);
                row.command = command.to_string();
                row
            })
            .collect()
    };
    let input = ["/usr/bin/python train.py --lr 1", "a\tb", "[kworker]", ""];
    for (command, expected) in [
        (CommandPolicy::Full, input),
        (
            CommandPolicy::Argv0,
            ["/usr/bin/python", "a", "[kworker]", ""],
        ),
        (CommandPolicy::Omit, ["", "", "", ""]),
    ] {
        let policy = ProcessPolicy {
            enabled: true,
            scope: ProcessScope::Gpu,
            command,
        };
        let mut got = rows(&input);
        apply_process_policy(&mut got, &policy);
        for (got, want) in got.iter().zip(rows(&expected)) {
            assert_eq!(got.command, want.command, "{command}");
            assert_eq!(got.process_name, want.process_name);
            assert_eq!(got.user, want.user);
        }
    }
}

/// The API keeps up to 16 frames of rows, so a row holds only the part of the
/// command line that can still be exported.
#[test]
fn command_policy_gives_back_the_memory_of_a_long_command_line() {
    use crate::parsing::sanitize::MAX_COMMAND_BYTES;
    // The cut falls inside a character of three bytes.
    let long = format!("python {}", "\u{ac00}".repeat(1 << 18));
    for (command, max_bytes) in [
        (CommandPolicy::Full, MAX_COMMAND_BYTES),
        (CommandPolicy::Argv0, "python".len()),
        (CommandPolicy::Omit, 0),
    ] {
        let policy = ProcessPolicy {
            enabled: true,
            scope: ProcessScope::Gpu,
            command,
        };
        let mut row = process(1, "uuid-a", 1, true);
        row.command = long.clone();
        let mut rows = [row];
        apply_process_policy(&mut rows, &policy);
        let kept = &rows[0].command;
        assert!(long.starts_with(kept.as_str()));
        assert!((max_bytes.saturating_sub(3)..=max_bytes).contains(&kept.len()));
        assert!(kept.capacity() <= max_bytes + 16, "{command}");
    }
}

#[test]
fn process_setting_names_round_trip() {
    for scope in [ProcessScope::Gpu, ProcessScope::All] {
        assert_eq!(scope.as_str().parse(), Ok(scope));
    }
    for command in [
        CommandPolicy::Full,
        CommandPolicy::Argv0,
        CommandPolicy::Omit,
    ] {
        assert_eq!(command.as_str().parse(), Ok(command));
    }
    assert!("ALL".parse::<ProcessScope>().is_err());
    assert!("none".parse::<CommandPolicy>().is_err());
}

/// A process that does nothing, stopped when dropped.
#[cfg(unix)]
pub(in crate::device) struct Sleeper(std::process::Child);

#[cfg(unix)]
impl Sleeper {
    pub(in crate::device) fn spawn() -> Self {
        let child = crate::utils::command::new_command("sleep")
            .arg("600")
            .spawn();
        Self(child.expect("spawn sleep"))
    }

    pub(in crate::device) fn pid(&self) -> u32 {
        self.0.id()
    }

    pub(in crate::device) fn stop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(unix)]
impl Drop for Sleeper {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The metadata lookup of the AMD plugin: rows for the requested PIDs only, and
/// a `System` that never held the others or keeps the ones that exited (issue
/// #577).
#[cfg(unix)]
#[test]
fn refresh_rows_for_pids_reads_and_keeps_only_those_processes() {
    let mut system = System::new().expect("system information");
    let (mut first, second) = (Sleeper::spawn(), Sleeper::spawn());
    let no_such_pid = u32::MAX - 1;

    let rows = refresh_rows_for_pids(&mut system, &HashSet::from([first.pid(), no_such_pid]));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].pid, first.pid());
    assert!(rows[0].command.contains("sleep 600"), "{}", rows[0].command);
    assert!(!rows[0].user.is_empty());
    assert!(rows[0].memory_rss > 0 && rows[0].memory_percent > 0.0);
    assert_eq!(system.processes().len(), 1, "no other process was read");

    first.stop();
    let rows = refresh_rows_for_pids(&mut system, &HashSet::from([second.pid()]));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].pid, second.pid());
    let held: Vec<u32> = system.processes().keys().map(|pid| pid.as_u32()).collect();
    assert_eq!(held, [second.pid()], "an exited process must not stay");
}

/// The Intel reader's lookup works on the shared table, which a whole-system
/// pass may keep filled. It drops its own earlier processes once they exited
/// and leaves all others alone, so its cost does not follow the size of the
/// table (issue #577).
#[cfg(target_os = "linux")]
#[test]
fn a_lookup_in_the_shared_table_leaves_unrelated_processes_alone() {
    let mut system = System::new().expect("system information");
    let (mut unrelated, mut earlier) = (Sleeper::spawn(), Sleeper::spawn());
    let (idle, current) = (Sleeper::spawn(), Sleeper::spawn());
    let filled = [&unrelated, &earlier, &idle, &current].map(|p| Pid::from_u32(p.pid()));
    let kind = process_row_refresh_kind();
    system.refresh_processes_specifics(sysinfo::ProcessesToUpdate::Some(&filled), true, kind);

    let mut seen = HashSet::new();
    let on_gpu = HashSet::from([earlier.pid(), idle.pid()]);
    let rows = refresh_rows_in_shared_table(&mut system, &on_gpu, &mut seen);
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.uses_gpu));

    unrelated.stop();
    earlier.stop();
    let on_gpu = HashSet::from([current.pid()]);
    let rows = refresh_rows_in_shared_table(&mut system, &on_gpu, &mut seen);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].pid, current.pid());
    let held = |pid| system.process(Pid::from_u32(pid)).is_some();
    assert!(!held(earlier.pid()), "an exited GPU process must not stay");
    assert!(held(unrelated.pid()), "a process nobody asked for was read");
    // The one that left the GPU alive is looked at until it exits.
    assert_eq!(seen, HashSet::from([idle.pid(), current.pid()]));
}

/// Time to look up the metadata of 5 GPU processes, by reading every process
/// as the AMD plugin did and by reading just those (issue #577).
///
/// ```text
/// cargo test --lib bench_gpu_process_metadata -- --ignored --nocapture
/// ```
#[cfg(unix)]
#[test]
#[ignore = "measurement: run with --ignored --nocapture"]
fn bench_gpu_process_metadata() {
    let sleepers: Vec<Sleeper> = (0..5).map(|_| Sleeper::spawn()).collect();
    let pids: HashSet<u32> = sleepers.iter().map(Sleeper::pid).collect();
    let measure = |lookup: &dyn Fn(&mut System) -> usize| {
        let mut system = System::new().expect("system information");
        lookup(&mut system);
        let mut times: Vec<std::time::Duration> = (0..20)
            .map(|_| {
                let started = std::time::Instant::now();
                assert!(lookup(&mut system) >= 5);
                started.elapsed()
            })
            .collect();
        times.sort();
        (system.processes().len(), times[0], times[10])
    };
    let kind = ProcessRefreshKind::nothing()
        .with_cpu()
        .with_memory()
        .with_user(UpdateKind::OnlyIfNotSet);
    let (held, min, median) = measure(&|system| {
        system.refresh_memory();
        system.refresh_processes_specifics(sysinfo::ProcessesToUpdate::All, true, kind);
        get_all_processes(system, &pids).len()
    });
    println!("every process: {held} held, min {min:?}, median {median:?}");
    let (held, min, median) = measure(&|system| refresh_rows_for_pids(system, &pids).len());
    println!("5 GPU processes: {held} held, min {min:?}, median {median:?}");
}
