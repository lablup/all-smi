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

use std::time::Instant;

use crate::app_state::AppState;
use crate::common::config::AppConfig;
use crate::metrics::energy::EnergyKey;
use crate::metrics::gpu_readings;

/// Host component of a device's energy key.
///
/// Local mode uses the hostname, as the exporter does. A remote host reports
/// its own hostname, so remote modes use the configured endpoint: otherwise
/// two hosts reporting the same name would share energy accounting.
fn energy_host(is_local_mode: bool, hostname: &str, host_id: &str) -> String {
    if is_local_mode { hostname } else { host_id }.to_string()
}

/// Aggregates data from multiple sources and manages history tracking
pub struct DataAggregator;

impl DataAggregator {
    pub fn new() -> Self {
        Self
    }

    /// Update utilization history for all metrics
    pub fn update_utilization_history(&self, state: &mut AppState) {
        // Always collect CPU statistics if available
        self.update_cpu_history(state);

        // Update GPU history if we have GPU data OR if we're on Apple Silicon
        self.update_gpu_history(state);
    }

    /// Feed the current `gpu_info`, `cpu_info`, and `chassis_info`
    /// samples into the energy integrator (issue #191).
    ///
    /// Devices that do not report power are silently skipped — the
    /// integrator's "has this device ever been seen?" check is what
    /// drives the Prometheus exporter's "no data → omit metric"
    /// behavior, so this preserves the contract that a zero counter
    /// is distinct from a missing counter.
    ///
    /// On the first sample for each `(host, device)` pair the method
    /// consults `state.energy_wal_replay`, and if the pair was
    /// previously written to the WAL, seeds the integrator's
    /// lifetime counter with the replayed value. This preserves
    /// Prometheus counter monotonicity across restarts.
    pub fn update_energy_counters(&self, state: &mut AppState) {
        let now = Instant::now();

        // Collect `(key, watts)` pairs first so we do not hold an
        // immutable borrow over `state.*_info` while taking the
        // mutable borrow on `state.energy`. `None` is a CPU or chassis that
        // was polled and had no reading.
        let mut samples: Vec<(EnergyKey, Option<f64>)> = Vec::with_capacity(
            state.gpu_info.len() + state.cpu_info.len() + state.chassis_info.len(),
        );

        let local = state.is_local_mode;

        // Per-GPU samples.
        // A GPU with no power reading contributes no sample at all. Feeding
        // the "unavailable" sentinel into the integrator would accumulate
        // negative joules and corrupt the running energy total (issue #325);
        // feeding a 0.0 would silently claim the device drew no energy.
        for gpu in &state.gpu_info {
            let host = energy_host(local, &gpu.hostname, &gpu.host_id);
            let key = EnergyKey::gpu(host, gpu.uuid.clone());
            if let Some(watts) = gpu.power_consumption_reading() {
                samples.push((key, Some(watts)));
            } else {
                state.energy.integrator_mut().note_seen(&key, now);
            }
        }

        // Per-CPU samples (Apple Silicon, some Intel/AMD chipsets).
        for cpu in &state.cpu_info {
            let key = EnergyKey::cpu(energy_host(local, &cpu.hostname, &cpu.host_id));
            samples.push((key, cpu.power_consumption));
        }

        // Per-chassis samples.
        for chassis in &state.chassis_info {
            let host = energy_host(local, &chassis.hostname, &chassis.host_id);
            let key = EnergyKey::chassis(host);
            samples.push((key, chassis.total_power_watts));
        }

        // First-sample WAL seeding. The index is populated by
        // `replay_from_path` at startup and shrinks as matches are
        // applied, so this runs in amortized O(1) per device.
        let wal_index = &mut state.energy_wal_replay;
        let integrator = state.energy.integrator_mut();
        for (key, watts) in samples {
            let Some(watts) = watts else {
                integrator.record_absence(&key, now);
                continue;
            };
            if !integrator.has_samples(&key) && !wal_index.is_empty() {
                wal_index.seed_if_matches(&key, integrator);
            }
            integrator.record_sample(key, now, watts);
        }
        state.finish_energy_cycle(now);
    }

    fn update_cpu_history(&self, state: &mut AppState) {
        if state.cpu_info.is_empty() {
            return;
        }

        let avg_cpu_utilization = state
            .cpu_info
            .iter()
            .map(|cpu| cpu.utilization)
            .sum::<f64>()
            / state.cpu_info.len() as f64;

        let avg_system_memory_usage = if !state.memory_info.is_empty() {
            state
                .memory_info
                .iter()
                .map(|mem| {
                    if mem.total_bytes > 0 {
                        (mem.used_bytes as f64 / mem.total_bytes as f64) * 100.0
                    } else {
                        0.0
                    }
                })
                .sum::<f64>()
                / state.memory_info.len() as f64
        } else {
            0.0
        };

        let cpu_temps: Vec<f64> = state
            .cpu_info
            .iter()
            .filter_map(|cpu| cpu.temperature.map(|t| t as f64))
            .collect();
        state.cpu_utilization_history.push_back(avg_cpu_utilization);
        state
            .system_memory_history
            .push_back(avg_system_memory_usage);
        if cpu_temps.is_empty() {
            // No CPU exposes a sensor (common on VMs): leave the history empty
            // so every reader shows N/A instead of a fabricated 0°C, and drop
            // stale readings if the sensor disappeared mid-session.
            state.cpu_temperature_history.clear();
        } else {
            let avg_cpu_temperature = cpu_temps.iter().sum::<f64>() / cpu_temps.len() as f64;
            state.cpu_temperature_history.push_back(avg_cpu_temperature);
        }

        // Keep only last N entries
        if state.cpu_utilization_history.len() > AppConfig::HISTORY_MAX_ENTRIES {
            state.cpu_utilization_history.pop_front();
        }
        if state.system_memory_history.len() > AppConfig::HISTORY_MAX_ENTRIES {
            state.system_memory_history.pop_front();
        }
        if state.cpu_temperature_history.len() > AppConfig::HISTORY_MAX_ENTRIES {
            state.cpu_temperature_history.pop_front();
        }
    }

    fn update_gpu_history(&self, state: &mut AppState) {
        let has_gpu_data = !state.gpu_info.is_empty();
        let is_apple_silicon = gpu_readings::has_apple_silicon(&state.gpu_info);

        if has_gpu_data
            && (state.gpu_info.iter().any(|gpu| gpu.total_memory > 0) || is_apple_silicon)
        {
            // Skip the cycle's GPU samples entirely when nothing reported,
            // rather than pushing a fabricated 0 into the history graphs.
            let avg_utilization = gpu_readings::mean_utilization(&state.gpu_info);

            let avg_memory = state
                .gpu_info
                .iter()
                .map(|gpu| {
                    if gpu.total_memory > 0 {
                        (gpu.used_memory as f64 / gpu.total_memory as f64) * 100.0
                    } else {
                        0.0
                    }
                })
                .sum::<f64>()
                / state.gpu_info.len() as f64;

            let avg_temperature = gpu_readings::mean_temperature(&state.gpu_info);

            if let Some(util) = avg_utilization {
                state.utilization_history.push_back(util);
            }
            state.memory_history.push_back(avg_memory);
            if let Some(temp) = avg_temperature {
                state.temperature_history.push_back(temp);
            }
            // A tick without a reading adds no point.
            if let Some(watts) =
                gpu_readings::view_power_watts(&state.gpu_info, state.is_local_mode)
            {
                state.package_power_history.push_back(watts);
            }

            if is_apple_silicon
                && let Some(watts) = gpu_readings::first_ane_power_watts(&state.gpu_info)
            {
                state.ane_power_history.push_back(watts);
            }
            if let Some(dla) = gpu_readings::mean_dla_utilization(&state.gpu_info) {
                state.dla_utilization_history.push_back(dla);
            }

            // Keep only last N entries as configured
            if state.utilization_history.len() > AppConfig::HISTORY_MAX_ENTRIES {
                state.utilization_history.pop_front();
            }
            if state.memory_history.len() > AppConfig::HISTORY_MAX_ENTRIES {
                state.memory_history.pop_front();
            }
            if state.temperature_history.len() > AppConfig::HISTORY_MAX_ENTRIES {
                state.temperature_history.pop_front();
            }
            if state.package_power_history.len() > AppConfig::HISTORY_MAX_ENTRIES {
                state.package_power_history.pop_front();
            }
            if state.ane_power_history.len() > AppConfig::HISTORY_MAX_ENTRIES {
                state.ane_power_history.pop_front();
            }
            if state.dla_utilization_history.len() > AppConfig::HISTORY_MAX_ENTRIES {
                state.dla_utilization_history.pop_front();
            }
        } else if !state.cpu_info.is_empty() {
            // Fallback to CPU-based statistics when no GPU is available
            self.update_fallback_history(state);
        }
    }

    fn update_fallback_history(&self, state: &mut AppState) {
        let avg_cpu_utilization = state
            .cpu_info
            .iter()
            .map(|cpu| cpu.utilization)
            .sum::<f64>()
            / state.cpu_info.len() as f64;

        let avg_memory_usage = if !state.memory_info.is_empty() {
            state
                .memory_info
                .iter()
                .map(|mem| {
                    if mem.total_bytes > 0 {
                        (mem.used_bytes as f64 / mem.total_bytes as f64) * 100.0
                    } else {
                        0.0
                    }
                })
                .sum::<f64>()
                / state.memory_info.len() as f64
        } else {
            0.0
        };

        // Use CPU temperature if available, otherwise use a placeholder
        let cpu_temps: Vec<f64> = state
            .cpu_info
            .iter()
            .filter_map(|cpu| cpu.temperature.map(|t| t as f64))
            .collect();
        let avg_temperature = if !cpu_temps.is_empty() {
            cpu_temps.iter().sum::<f64>() / cpu_temps.len() as f64
        } else {
            0.0
        };

        state.utilization_history.push_back(avg_cpu_utilization);
        state.memory_history.push_back(avg_memory_usage);
        state.temperature_history.push_back(avg_temperature);
        state.package_power_history.push_back(0.0);

        // Keep only last N entries as configured
        if state.utilization_history.len() > AppConfig::HISTORY_MAX_ENTRIES {
            state.utilization_history.pop_front();
        }
        if state.memory_history.len() > AppConfig::HISTORY_MAX_ENTRIES {
            state.memory_history.pop_front();
        }
        if state.temperature_history.len() > AppConfig::HISTORY_MAX_ENTRIES {
            state.temperature_history.pop_front();
        }
        if state.package_power_history.len() > AppConfig::HISTORY_MAX_ENTRIES {
            state.package_power_history.pop_front();
        }
    }
}

impl Default for DataAggregator {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::thread;
    use std::time::Duration;

    use super::*;
    use crate::device::ChassisInfo;

    fn cpu_with_temperature(temperature: Option<u32>) -> crate::device::CpuInfo {
        crate::device::CpuInfo {
            host_id: "localhost".to_string(),
            hostname: "testhost".to_string(),
            instance: "testhost".to_string(),
            cpu_model: "Test CPU".to_string(),
            architecture: "x86_64".to_string(),
            socket_count: 1,
            total_cores: 4,
            total_threads: 4,
            base_frequency_mhz: 2400,
            max_frequency_mhz: 3600,
            cache_size_mb: 16,
            utilization: 10.0,
            temperature,
            ..crate::device::CpuInfo::test_default()
        }
    }

    /// Issue #549: a tick without a package or ANE reading adds no point, and
    /// a remote cluster keeps charting the GPUs' power.
    #[test]
    fn unread_power_rails_add_no_history_points() {
        use crate::metrics::gpu_readings::tests::apple;

        let aggregator = DataAggregator::new();
        let mut state = AppState::new();
        state.is_local_mode = true;

        state.gpu_info = vec![apple(None)];
        aggregator.update_gpu_history(&mut state);
        assert!(state.package_power_history.is_empty());
        assert!(state.ane_power_history.is_empty());

        state.gpu_info = vec![apple(Some("12500"))];
        state.gpu_info[0].ane_utilization = 500.0;
        aggregator.update_gpu_history(&mut state);
        assert_eq!(state.package_power_history.back(), Some(&12.5));
        assert_eq!(state.ane_power_history.back(), Some(&0.5));

        state.is_local_mode = false;
        state.gpu_info = vec![apple(None)];
        aggregator.update_gpu_history(&mut state);
        assert_eq!(state.package_power_history.back(), Some(&3.0));
        assert_eq!(state.ane_power_history.len(), 1);
    }

    #[test]
    fn cpu_temperature_history_stays_empty_without_a_sensor() {
        let mut state = AppState::new();
        let aggregator = DataAggregator::new();

        state.cpu_info = vec![cpu_with_temperature(Some(55))];
        aggregator.update_cpu_history(&mut state);
        assert_eq!(state.cpu_temperature_history.back().copied(), Some(55.0));

        // A sensor-less host (e.g. a VM) must read N/A, not 0°C, and must not
        // keep showing the last real reading.
        state.cpu_info = vec![cpu_with_temperature(None)];
        aggregator.update_cpu_history(&mut state);
        assert!(state.cpu_temperature_history.is_empty());
        assert_eq!(
            state.cpu_utilization_history.len(),
            2,
            "other CPU histories keep advancing"
        );
    }

    /// Issue #549: CPU and chassis time without a reading is not charged at
    /// the last reading, however long it lasted. GPUs keep their old rule.
    #[test]
    fn unread_cpu_and_chassis_power_adds_no_energy() {
        use crate::device::CpuInfo;
        use crate::metrics::energy::EnergyAccountant;
        use crate::metrics::gpu_readings::tests::apple;

        let mut state = AppState::new();
        state.energy = EnergyAccountant::new(Duration::from_millis(1));
        state.is_local_mode = true;
        let aggregator = DataAggregator::new();
        // Two polls without a reading, further apart than the gap threshold.
        for watts in [Some(60.0), None, None, Some(60.0)] {
            state.gpu_info = vec![apple(None)];
            if watts.is_none() {
                state.gpu_info[0].power_consumption = crate::device::types::GPU_METRIC_UNAVAILABLE;
            }
            state.cpu_info = vec![CpuInfo {
                power_consumption: watts,
                ..CpuInfo::test_default()
            }];
            state.chassis_info = vec![ChassisInfo {
                total_power_watts: watts,
                ..Default::default()
            }];
            aggregator.update_energy_counters(&mut state);
            thread::sleep(Duration::from_millis(5));
        }
        let gpu = &state.gpu_info[0];
        let gpu = EnergyKey::gpu(gpu.hostname.clone(), gpu.uuid.clone());
        let integrator = state.energy.integrator();
        assert_eq!(integrator.session_joules(&EnergyKey::cpu("")), 0.0);
        assert_eq!(integrator.session_joules(&EnergyKey::chassis("")), 0.0);
        assert!(integrator.session_joules(&gpu) > 0.0);
        assert!(integrator.has_samples(&EnergyKey::cpu("")));
    }

    /// Unix only: on Windows an `Instant` an hour ago may not exist.
    #[cfg(unix)]
    #[test]
    fn a_cycle_evicts_devices_that_have_been_idle() {
        let mut state = AppState::new();
        state.fill_energy_with_idle_devices();
        DataAggregator::new().update_energy_counters(&mut state);
        assert_eq!(state.energy.integrator().iter_stats().count(), 0);
    }

    #[test]
    fn remote_chassis_energy_uses_endpoint_identity_for_duplicate_hostnames() {
        let mut state = AppState::new();
        state.is_local_mode = false;
        state.chassis_info = vec![
            ChassisInfo {
                host_id: "endpoint-a:9090".to_string(),
                hostname: "reported-hostname".to_string(),
                total_power_watts: Some(100.0),
                ..Default::default()
            },
            ChassisInfo {
                host_id: "endpoint-b:9090".to_string(),
                hostname: "reported-hostname".to_string(),
                total_power_watts: Some(200.0),
                ..Default::default()
            },
        ];
        let aggregator = DataAggregator::new();

        aggregator.update_energy_counters(&mut state);
        thread::sleep(Duration::from_millis(1));
        aggregator.update_energy_counters(&mut state);

        let first = EnergyKey::chassis("endpoint-a:9090");
        let second = EnergyKey::chassis("endpoint-b:9090");
        let shared_hostname = EnergyKey::chassis("reported-hostname");
        let integrator = state.energy.integrator();
        assert!(integrator.has_samples(&first));
        assert!(integrator.has_samples(&second));
        assert_eq!(integrator.session_joules(&shared_hostname), 0.0);
        assert!(integrator.session_joules(&first) > 0.0);
        assert!(integrator.session_joules(&second) > integrator.session_joules(&first));
    }

    /// Issue #576: `hostname` comes from the endpoint, `host_id` from the
    /// configuration.
    #[test]
    fn remote_gpu_and_cpu_energy_uses_the_endpoint_identity() {
        use crate::device::CpuInfo;
        use crate::metrics::gpu_readings::tests::apple;

        let tracked = |is_local_mode: bool| {
            let mut state = AppState::new();
            state.is_local_mode = is_local_mode;
            for host_id in ["endpoint-a:9090", "endpoint-b:9090"] {
                let mut gpu = apple(None);
                gpu.host_id = host_id.to_string();
                gpu.hostname = "reported".to_string();
                gpu.uuid = "GPU-1".to_string();
                gpu.power_consumption = 100.0;
                state.gpu_info.push(gpu);
                state.cpu_info.push(CpuInfo {
                    host_id: host_id.to_string(),
                    hostname: "reported".to_string(),
                    power_consumption: Some(50.0),
                    ..CpuInfo::test_default()
                });
            }
            DataAggregator::new().update_energy_counters(&mut state);
            let integrator = state.energy.integrator();
            ["endpoint-a:9090", "endpoint-b:9090", "reported"].map(|host| {
                (
                    integrator.has_samples(&EnergyKey::gpu(host, "GPU-1")),
                    integrator.has_samples(&EnergyKey::cpu(host)),
                )
            })
        };
        let (yes, no) = ((true, true), (false, false));
        assert_eq!(tracked(false), [yes, yes, no]);
        assert_eq!(tracked(true), [no, no, yes]);
    }
}
