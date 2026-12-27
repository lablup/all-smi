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

//! Coverage test for [`Snapshot::sanitize_untrusted`]: every string in a
//! snapshot is tainted in turn, so a field the sanitizer misses, now or after
//! a new field is added, fails here.

use std::collections::HashMap;

use serde_json::Value;

use super::*;
use crate::device::types::{
    AppleSiliconCpuInfo, CoreType, CoreUtilization, CpuPlatformType, CpuSocketInfo, CpuTier,
    FanInfo, GpmMetrics, NvLinkRemoteDevice, NvLinkRemoteType, PsuInfo, PsuStatus,
};
use crate::parsing::sanitize::is_terminal_unsafe;

/// Appended to a string to taint it: controls and a line break.
pub(crate) const TAINT: &str = "\u{1b}\u{7}\n\u{202e}";

/// A snapshot with one row per section and every optional field set. The
/// struct literals are complete on purpose, so a new field has to be added.
pub(crate) fn populated_snapshot() -> Snapshot {
    let s = |v: &str| v.to_string();
    Snapshot {
        schema: SNAPSHOT_SCHEMA_VERSION,
        timestamp: s("2026-04-20T00:00:00Z"),
        hostname: s("node"),
        gpus: Some(vec![GpuInfo {
            uuid: s("GPU-0"),
            time: s("t"),
            name: s("Accelerator"),
            device_type: s("GPU"),
            host_id: s("node"),
            hostname: s("node"),
            instance: s("node"),
            utilization: 10.0,
            ane_utilization: 1.0,
            dla_utilization: Some(1.0),
            tensorcore_utilization: Some(1.0),
            temperature: 40,
            used_memory: 1 << 30,
            total_memory: 1 << 34,
            frequency: 1000,
            power_consumption: 50.0,
            gpu_core_count: Some(8),
            temperature_threshold_slowdown: Some(90),
            temperature_threshold_shutdown: Some(95),
            temperature_threshold_max_operating: Some(85),
            temperature_threshold_acoustic: Some(80),
            performance_state: Some(0),
            fan_speed_rpm: Some(1000),
            numa_node_id: Some(0),
            gsp_firmware_mode: Some(1),
            gsp_firmware_version: Some(s("550.1")),
            nvlink_remote_devices: vec![NvLinkRemoteDevice {
                link_index: 0,
                remote_type: NvLinkRemoteType::Gpu,
                bandwidth_mb_s: Some(1000),
            }],
            gpm_metrics: Some(GpmMetrics {
                sm_occupancy: Some(0.5),
                memory_bandwidth_utilization: Some(0.5),
            }),
            detail: HashMap::from([(s("driver_version"), s("550.1"))]),
        }]),
        cpus: Some(vec![CpuInfo {
            index: 0,
            host_id: s("node"),
            hostname: s("node"),
            instance: s("node"),
            cpu_model: s("CPU"),
            architecture: s("arm64"),
            platform_type: CpuPlatformType::Other(s("Other")),
            socket_count: 1,
            total_cores: 1,
            total_threads: 1,
            base_frequency_mhz: 1000,
            max_frequency_mhz: 2000,
            cache_size_mb: 1,
            utilization: 10.0,
            temperature: Some(40),
            power_consumption: Some(5.0),
            per_socket_info: vec![CpuSocketInfo {
                socket_id: 0,
                utilization: 10.0,
                cores: 1,
                threads: 1,
                temperature: Some(40),
                frequency_mhz: 1000,
            }],
            apple_silicon_info: Some(AppleSiliconCpuInfo {
                s_core_count: 1,
                p_core_count: 1,
                e_core_count: 1,
                gpu_core_count: 1,
                s_core_utilization: 1.0,
                p_core_utilization: 1.0,
                e_core_utilization: 1.0,
                ane_ops_per_second: Some(1.0),
                s_cluster_frequency_mhz: Some(1),
                p_cluster_frequency_mhz: Some(1),
                e_cluster_frequency_mhz: Some(1),
                s_core_l2_cache_mb: Some(1),
                p_core_l2_cache_mb: Some(1),
                e_core_l2_cache_mb: Some(1),
            }),
            cpu_tiers: vec![CpuTier {
                label: s("P"),
                core_type: CoreType::Performance,
                core_count: 1,
                utilization: 10.0,
                frequency_mhz: Some(1000),
                l2_cache_mb: Some(1),
            }],
            per_core_utilization: vec![CoreUtilization {
                core_id: 0,
                core_type: CoreType::Performance,
                utilization: 10.0,
                tier_index: Some(0),
            }],
            time: s("t"),
        }]),
        memory: Some(vec![MemoryInfo {
            index: 0,
            host_id: s("node"),
            hostname: s("node"),
            instance: s("node"),
            total_bytes: 1 << 34,
            used_bytes: 1 << 33,
            available_bytes: 1 << 33,
            free_bytes: 1 << 33,
            buffers_bytes: 1,
            cached_bytes: 1,
            swap_total_bytes: 1,
            swap_used_bytes: 1,
            swap_free_bytes: 0,
            utilization: 50.0,
            time: s("t"),
        }]),
        chassis: Some(vec![ChassisInfo {
            host_id: s("node"),
            hostname: s("node"),
            instance: s("node"),
            total_power_watts: Some(100.0),
            inlet_temperature: Some(20.0),
            outlet_temperature: Some(30.0),
            thermal_pressure: Some(s("Nominal")),
            fan_speeds: vec![FanInfo {
                id: 0,
                name: s("fan"),
                speed_rpm: 1000,
                max_rpm: 2000,
            }],
            psu_status: vec![PsuInfo {
                id: 0,
                name: s("psu"),
                status: PsuStatus::Ok,
                power_watts: Some(100.0),
            }],
            detail: HashMap::from([(s("bmc"), s("ok"))]),
            time: s("t"),
        }]),
        processes: Some(vec![ProcessInfo {
            device_id: 0,
            device_uuid: s("GPU-0"),
            pid: 4242,
            process_name: s("worker"),
            used_memory: 1 << 20,
            cpu_percent: 1.0,
            memory_percent: 1.0,
            memory_rss: 1024,
            memory_vms: 2048,
            user: s("alice"),
            state: s("R"),
            start_time: s("00:00"),
            cpu_time: 1,
            command: s("worker --run"),
            ppid: 1,
            threads: 1,
            uses_gpu: true,
            priority: 20,
            nice_value: 0,
            gpu_utilization: 1.0,
        }]),
        storage: Some(vec![StorageInfo {
            mount_point: s("/data"),
            total_bytes: 1 << 40,
            available_bytes: 1 << 39,
            host_id: s("node"),
            hostname: s("node"),
            index: 0,
        }]),
        errors: vec![SnapshotError {
            section: s("gpu"),
            kind: s("error"),
            message: s("failed"),
        }],
    }
}

/// JSON pointers of every string leaf. Fails on `null` and on empty arrays,
/// which would hide the strings a populated value could hold.
fn string_leaves(value: &Value, path: &str, out: &mut Vec<String>) {
    match value {
        Value::String(_) => out.push(path.to_string()),
        Value::Array(items) => {
            assert!(!items.is_empty(), "{path} is empty; populate it");
            for (i, item) in items.iter().enumerate() {
                string_leaves(item, &format!("{path}/{i}"), out);
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                string_leaves(item, &format!("{path}/{key}"), out);
            }
        }
        Value::Null => panic!("{path} is null; populate it"),
        Value::Bool(_) | Value::Number(_) => {}
    }
}

fn taint_leaf(value: &mut Value, pointer: &str) {
    if let Some(Value::String(s)) = value.pointer_mut(pointer) {
        s.push_str(TAINT);
    }
}

fn parse(value: &Value) -> Option<Snapshot> {
    serde_json::from_value(value.clone()).ok()
}

/// [`populated_snapshot`] as JSON with every free-form string tainted. The
/// timestamp is left alone so the frame still sorts correctly.
pub(crate) fn tainted_snapshot_json() -> Value {
    let mut value = serde_json::to_value(populated_snapshot()).unwrap();
    let mut leaves = Vec::new();
    string_leaves(&value, "", &mut leaves);
    for leaf in leaves.iter().filter(|leaf| *leaf != "/timestamp") {
        let mut candidate = value.clone();
        taint_leaf(&mut candidate, leaf);
        if parse(&candidate).is_some() {
            value = candidate;
        }
    }
    value
}

#[test]
fn every_string_leaf_is_sanitized() {
    let clean = serde_json::to_value(populated_snapshot()).unwrap();
    let mut leaves = Vec::new();
    string_leaves(&clean, "", &mut leaves);

    let mut enum_typed = Vec::new();
    for leaf in &leaves {
        let mut tainted = clean.clone();
        taint_leaf(&mut tainted, leaf);
        let Some(mut snap) = parse(&tainted) else {
            enum_typed.push(leaf.as_str());
            continue;
        };
        snap.sanitize_untrusted(&IngestLimits::RECORDING);
        let after = serde_json::to_value(&snap).unwrap();
        let text = after.pointer(leaf).and_then(Value::as_str).unwrap();
        assert!(!text.chars().any(is_terminal_unsafe), "{leaf}: {text:?}");
    }

    // Only closed enums may be skipped.
    enum_typed.sort_unstable();
    assert_eq!(
        enum_typed,
        [
            "/chassis/0/psu_status/0/status",
            "/cpus/0/cpu_tiers/0/core_type",
            "/cpus/0/per_core_utilization/0/core_type",
            "/gpus/0/nvlink_remote_devices/0/remote_type",
        ]
    );
}

#[test]
fn detail_keys_are_sanitized() {
    let mut snap = populated_snapshot();
    let key = format!("key{TAINT}");
    snap.gpus.as_mut().unwrap()[0]
        .detail
        .insert(key.clone(), String::new());
    snap.chassis.as_mut().unwrap()[0]
        .detail
        .insert(key, String::new());
    snap.sanitize_untrusted(&IngestLimits::RECORDING);
    assert!(snap.gpus.unwrap()[0].detail.contains_key("key "));
    assert!(snap.chassis.unwrap()[0].detail.contains_key("key "));
}

#[test]
fn clean_snapshot_is_unchanged() {
    let mut snap = populated_snapshot();
    let before = serde_json::to_value(&snap).unwrap();
    snap.sanitize_untrusted(&IngestLimits::SINGLE_HOST);
    assert_eq!(serde_json::to_value(&snap).unwrap(), before);
}

#[test]
fn each_section_uses_its_own_row_cap() {
    let mut snap = populated_snapshot();
    let gpu = snap.gpus.as_ref().unwrap()[0].clone();
    let process = snap.processes.as_ref().unwrap()[0].clone();
    snap.gpus = Some(vec![gpu; 5]);
    snap.processes = Some(vec![process; 5]);
    snap.sanitize_untrusted(&IngestLimits {
        devices_per_type: 2,
        process_rows: 3,
    });
    assert_eq!(snap.gpus.unwrap().len(), 2);
    assert_eq!(snap.processes.unwrap().len(), 3);
}

#[test]
fn nested_lists_and_ratios_are_bounded() {
    let mut snap = populated_snapshot();
    let gpu = &mut snap.gpus.as_mut().unwrap()[0];
    gpu.nvlink_remote_devices = vec![gpu.nvlink_remote_devices[0].clone(); 5000];
    gpu.gpm_metrics = Some(GpmMetrics {
        sm_occupancy: Some(f32::INFINITY),
        memory_bandwidth_utilization: Some(1.0),
    });
    let cpu = &mut snap.cpus.as_mut().unwrap()[0];
    cpu.per_socket_info = vec![cpu.per_socket_info[0].clone(); 5000];
    cpu.per_core_utilization = vec![cpu.per_core_utilization[0].clone(); 5000];
    cpu.cpu_tiers = vec![cpu.cpu_tiers[0].clone(); 5000];
    let chassis = &mut snap.chassis.as_mut().unwrap()[0];
    chassis.fan_speeds = vec![chassis.fan_speeds[0].clone(); 5000];
    chassis.psu_status = vec![chassis.psu_status[0].clone(); 5000];

    snap.sanitize_untrusted(&IngestLimits::RECORDING);

    let gpu = &snap.gpus.unwrap()[0];
    assert_eq!(gpu.nvlink_remote_devices.len(), 32);
    let gpm = gpu.gpm_metrics.as_ref().unwrap();
    assert_eq!(gpm.sm_occupancy, None);
    assert_eq!(gpm.memory_bandwidth_utilization, Some(1.0));
    let cpu = &snap.cpus.unwrap()[0];
    assert_eq!(cpu.per_socket_info.len(), 1024);
    assert_eq!(cpu.per_core_utilization.len(), 1024);
    assert_eq!(cpu.cpu_tiers.len(), 64);
    let chassis = &snap.chassis.unwrap()[0];
    assert_eq!(chassis.fan_speeds.len(), 256);
    assert_eq!(chassis.psu_status.len(), 256);
}
