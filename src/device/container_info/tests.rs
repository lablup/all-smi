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

#[cfg(test)]
use crate::device::container_info::{ContainerInfo, parse_cpu_stat_with_container_limits};

#[test]
fn test_parse_cpuset_range() {
    // Test single CPU
    let result = ContainerInfo::parse_cpuset_range("0");
    assert_eq!(result, Some(vec![0]));

    // Test CPU range
    let result = ContainerInfo::parse_cpuset_range("0-3");
    assert_eq!(result, Some(vec![0, 1, 2, 3]));

    // Test multiple CPUs
    let result = ContainerInfo::parse_cpuset_range("0,2,4");
    assert_eq!(result, Some(vec![0, 2, 4]));

    // Test mixed range and individual CPUs
    let result = ContainerInfo::parse_cpuset_range("0-2,5,7-8");
    assert_eq!(result, Some(vec![0, 1, 2, 5, 7, 8]));

    // Test empty string
    let result = ContainerInfo::parse_cpuset_range("");
    assert_eq!(result, None);

    // Test invalid input
    let result = ContainerInfo::parse_cpuset_range("invalid");
    assert_eq!(result, None);
}

#[test]
fn test_calculate_effective_cpus() {
    // Test with no limits
    let effective = ContainerInfo::calculate_effective_cpus(None, None, None, &None);
    assert!(effective > 0.0); // Should be system CPU count

    // Test with quota limit (2 CPUs worth)
    let effective = ContainerInfo::calculate_effective_cpus(
        Some(200000), // 200ms quota
        Some(100000), // 100ms period
        None,
        &None,
    );
    assert_eq!(effective, 2.0);

    // Test with quota limit (0.5 CPUs)
    let effective = ContainerInfo::calculate_effective_cpus(
        Some(50000),  // 50ms quota
        Some(100000), // 100ms period
        None,
        &None,
    );
    assert_eq!(effective, 0.5);

    // Test with cpuset limit
    let cpuset = Some(vec![0, 1, 2, 3]);
    let effective = ContainerInfo::calculate_effective_cpus(None, None, None, &cpuset);
    assert_eq!(effective, 4.0);

    // Test with both quota and cpuset (quota more restrictive)
    let effective = ContainerInfo::calculate_effective_cpus(
        Some(100000), // 100ms quota = 1 CPU
        Some(100000), // 100ms period
        None,
        &cpuset,
    );
    assert_eq!(effective, 1.0); // Min of quota (1) and cpuset (4)

    // Test with both quota and cpuset (cpuset more restrictive)
    let cpuset = Some(vec![0, 1]);
    let effective = ContainerInfo::calculate_effective_cpus(
        Some(300000), // 300ms quota = 3 CPUs
        Some(100000), // 100ms period
        None,
        &cpuset,
    );
    assert_eq!(effective, 2.0); // Min of quota (3) and cpuset (2)
}

#[cfg(target_os = "linux")]
#[test]
fn test_container_detection() {
    // This test will pass/fail depending on whether it's run in a container
    let info = ContainerInfo::detect();

    // Just verify the struct is created properly
    assert!(info.effective_cpu_count > 0.0);

    if info.is_container {
        println!(
            "Running in container with {} effective CPUs",
            info.effective_cpu_count
        );
        if let Some(quota) = info.cpu_quota {
            println!("CPU quota: {quota}");
        }
        if let Some(period) = info.cpu_period {
            println!("CPU period: {period}");
        }
        if let Some(cpuset) = &info.cpuset_cpus {
            println!("CPUSet: {cpuset:?}");
        }
        if let Some(mem_limit) = info.memory_limit_bytes {
            println!("Memory limit: {} MB", mem_limit / 1024 / 1024);
        }
    } else {
        println!("Not running in a container");
    }
}

#[test]
fn test_memory_limit_detection() {
    // Test that memory limit detection works
    let info = ContainerInfo::detect();

    if info.is_container {
        // In a container, we should have memory limits
        if let Some(limit) = info.memory_limit_bytes {
            assert!(limit > 0);
            println!("Container memory limit: {limit} bytes");
        }
    } else {
        // Not in a container, memory limits should be None
        assert!(info.memory_limit_bytes.is_none());
    }
}

#[test]
fn test_get_current_memory_usage() {
    let info = ContainerInfo::detect();

    if info.is_container {
        // In a container, we should be able to get memory usage
        let usage = info.get_current_memory_usage();
        if let Some(usage_bytes) = usage {
            assert!(usage_bytes > 0);
            println!("Current memory usage: {} MB", usage_bytes / 1024 / 1024);
        }
    }
}

/// A range wider than any machine is dropped instead of being expanded.
#[test]
fn an_oversized_cpuset_range_is_not_expanded() {
    assert_eq!(ContainerInfo::parse_cpuset_range("0-100000"), None);
    assert_eq!(ContainerInfo::parse_cpuset_range("0-4294967295"), None);
    assert_eq!(
        ContainerInfo::parse_cpuset_range("0-4294967295,3"),
        Some(vec![3])
    );
}

#[test]
fn an_extreme_cpu_weight_saturates() {
    assert_eq!(ContainerInfo::shares_from_weight(100), 1024);
    assert_eq!(ContainerInfo::shares_from_weight(u64::MAX), u64::MAX / 100);
}

/// With no allowed CPU there is nothing to scale by: the reading stays the
/// host's instead of becoming 100% through a division by zero.
#[test]
fn an_empty_allowed_set_leaves_the_utilization_unscaled() {
    let info = ContainerInfo {
        is_container: true,
        cpu_quota: None,
        cpu_period: None,
        cpu_shares: None,
        cpuset_cpus: Some(Vec::new()),
        effective_cpu_count: 0.0,
        memory_limit_bytes: None,
        memory_soft_limit_bytes: None,
        memory_swap_limit_bytes: None,
    };
    let (utilization, cores) =
        parse_cpu_stat_with_container_limits("cpu  20 0 5 75 0 0 0 0 0 0\n", &info);
    assert_eq!(utilization, 25.0);
    assert!(cores.is_empty());
}

/// A root directory holding the files detection reads, for a process in the
/// cgroup v2 path `cgroup`.
fn cgroup_v2_root(cgroup: &str, files: &[(&str, &str)]) -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("temp dir");
    let write = |path: &str, content: &str| {
        let path = root.path().join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create directory");
        std::fs::write(path, content).expect("write fixture");
    };
    write("proc/self/cgroup", &format!("0::{cgroup}\n"));
    write(
        "proc/self/mountinfo",
        "40 30 0:34 / /sys/fs/cgroup rw,nosuid shared:10 - cgroup2 cgroup2 rw\n",
    );
    for (path, content) in files {
        write(path, content);
    }
    root
}

/// Every service and login shell of a systemd host runs in a cgroup below
/// the root, so the path alone does not make it a container.
#[test]
fn a_systemd_slice_without_limits_is_not_a_container() {
    for cgroup in [
        "/system.slice/all-smi.service",
        "/user.slice/user-1000.slice/session-3.scope",
    ] {
        let dir = format!("sys/fs/cgroup{cgroup}");
        let root = cgroup_v2_root(
            cgroup,
            &[
                (&format!("{dir}/cpu.max"), "max 100000\n"),
                (&format!("{dir}/memory.max"), "max\n"),
                (&format!("{dir}/cpuset.cpus"), "\n"),
            ],
        );
        assert!(!ContainerInfo::is_in_container_at(root.path()), "{cgroup}");
    }
    let bare = cgroup_v2_root("/system.slice/all-smi.service", &[]);
    assert!(!ContainerInfo::is_in_container_at(bare.path()));
}

#[test]
fn a_cgroup_with_a_finite_limit_is_a_container() {
    for (file, limit) in [
        // The cgroup's own directory, and the mount root, which is the
        // container's own cgroup when only that part is mounted.
        ("sys/fs/cgroup/pod/app/memory.max", "1073741824\n"),
        ("sys/fs/cgroup/pod/app/cpu.max", "200000 100000\n"),
        ("sys/fs/cgroup/pod/app/cpuset.cpus", "0-3\n"),
        ("sys/fs/cgroup/memory.max", "1073741824\n"),
    ] {
        let root = cgroup_v2_root("/pod/app", &[(file, limit)]);
        assert!(ContainerInfo::is_in_container_at(root.path()), "{file}");
    }
}

/// Containers whose limit is on a parent cgroup, or that have none. The
/// fixtures carry no readable limit, so only the marker can tell.
#[test]
fn containers_without_a_limit_of_their_own_are_recognised() {
    // systemd-nspawn or LXC running systemd: the service path looks like a
    // host's, and only the inherited `cpuset.cpus.effective` is limited.
    let service = "/system.slice/x.service";
    let nspawn = cgroup_v2_root(
        service,
        &[
            ("run/systemd/container", "systemd-nspawn\n"),
            ("sys/fs/cgroup/system.slice/x.service/cpuset.cpus", "\n"),
            ("sys/fs/cgroup/cpuset.cpus.effective", "4-7\n"),
        ],
    );
    assert!(ContainerInfo::is_in_container_at(nspawn.path()));

    let pod = "/kubepods.slice/kubepods-burstable.slice/cri-containerd-abc.scope";
    let kubernetes = cgroup_v2_root(pod, &[]);
    assert!(ContainerInfo::is_in_container_at(kubernetes.path()));

    for cgroup in ["/", "/user.slice/user-1000.slice/libpod-abc.scope"] {
        let podman = cgroup_v2_root(cgroup, &[("run/.containerenv", "")]);
        assert!(ContainerInfo::is_in_container_at(podman.path()), "{cgroup}");
    }
}

/// The counters are summed, which must not overflow.
#[test]
fn extreme_cpu_counters_do_not_overflow() {
    let info = ContainerInfo {
        is_container: false,
        cpu_quota: None,
        cpu_period: None,
        cpu_shares: None,
        cpuset_cpus: None,
        effective_cpu_count: 1.0,
        memory_limit_bytes: None,
        memory_soft_limit_bytes: None,
        memory_swap_limit_bytes: None,
    };
    let max = u64::MAX;
    let stat = format!("cpu  {max} 0 0 {max} {max} 0 0 0 0 0\n");
    let (utilization, _) = parse_cpu_stat_with_container_limits(&stat, &info);
    assert!((0.0..=100.0).contains(&utilization), "{utilization}");
}

#[test]
fn container_markers_need_no_limit() {
    let docker = cgroup_v2_root("/system.slice/docker-abc.scope", &[]);
    assert!(ContainerInfo::is_in_container_at(docker.path()));
    let dockerenv = cgroup_v2_root("/", &[(".dockerenv", "")]);
    assert!(ContainerInfo::is_in_container_at(dockerenv.path()));
    let root_cgroup = cgroup_v2_root("/", &[]);
    assert!(!ContainerInfo::is_in_container_at(root_cgroup.path()));
}
