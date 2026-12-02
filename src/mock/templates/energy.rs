//! `all_smi_energy_consumed_joules_total` for the mock, integrated from the
//! power the mock itself serves.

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

//! The real exporter feeds every collection tick's power readings into a
//! trapezoidal integrator (`src/metrics/energy.rs`): one key per GPU row
//! that reports power, one for a CPU that reports power (macOS only) and
//! one for a chassis with a total. `src/api/metrics/energy.rs` then writes
//! the family with `host, scope[, gpu_index, gpu_uuid]` labels, skipping
//! keys whose lifetime is still zero, and leaves the family out entirely
//! while no key has a sample.
//!
//! [`EnergyMeter`] does the same with the power samples of each rendered
//! mock body, so the counter is exactly the integral of the power series
//! the same mock serves, sampled at its update ticks.

use std::time::{Duration, Instant};

use super::exposition::{GPU_POWER_FAMILY, label_value, sample_value};

/// The integrator's default gap threshold
/// (`DEFAULT_GAP_INTERPOLATE_SECONDS`): longer gaps hold the last reading.
const GAP_INTERPOLATE: Duration = Duration::from_secs(10);

/// The metric family name.
pub const ENERGY_FAMILY: &str = "all_smi_energy_consumed_joules_total";

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Scope {
    Gpu { index: usize, uuid: String },
    Cpu,
    Chassis,
}

#[derive(Debug, Clone)]
struct Device {
    host: String,
    scope: Scope,
    last: Option<(Instant, f64)>,
    joules: f64,
}

/// Per-device energy accumulated from the mock's own power samples.
#[derive(Debug, Clone, Default)]
pub struct EnergyMeter {
    devices: Vec<Device>,
}

/// The power samples a body carries, keyed as the collection loop keys
/// them: `(host, scope, watts)`.
fn power_samples(body: &str) -> Vec<(String, Scope, f64)> {
    let mut samples = Vec::new();
    for line in body.lines() {
        let Some((name, _)) = line.split_once('{') else {
            continue;
        };
        let Some(watts) = sample_value(line) else {
            continue;
        };
        let sample = match name {
            GPU_POWER_FAMILY => {
                let host = label_value(line, "instance");
                let uuid = label_value(line, "gpu_uuid");
                let index = label_value(line, "gpu_index").and_then(|i| i.parse().ok());
                match (host, uuid, index) {
                    (Some(host), Some(uuid), Some(index)) => (
                        host.to_string(),
                        Scope::Gpu {
                            index,
                            uuid: uuid.to_string(),
                        },
                    ),
                    _ => continue,
                }
            }
            "all_smi_cpu_power_consumption_watts" => match label_value(line, "hostname") {
                Some(host) => (host.to_string(), Scope::Cpu),
                None => continue,
            },
            "all_smi_chassis_power_watts" => match label_value(line, "hostname") {
                Some(host) => (host.to_string(), Scope::Chassis),
                None => continue,
            },
            _ => continue,
        };
        samples.push((sample.0, sample.1, watts));
    }
    samples
}

/// A reading the integrator accepts: negative or non-finite becomes 0.
fn sanitize(watts: f64) -> f64 {
    if watts.is_finite() && watts > 0.0 {
        watts
    } else {
        0.0
    }
}

impl EnergyMeter {
    /// Integrate the power samples of a freshly rendered body taken at
    /// `now`, with the integrator's rules: trapezoid up to the gap
    /// threshold, hold-last beyond it, nothing on the first sample.
    pub fn record(&mut self, body: &str, now: Instant) {
        for (host, scope, watts) in power_samples(body) {
            let same_key = |d: &Device| {
                d.host == host
                    && match (&d.scope, &scope) {
                        // The exporter keys GPUs by uuid; the index is
                        // only the label it looks up for the row.
                        (Scope::Gpu { uuid: a, .. }, Scope::Gpu { uuid: b, .. }) => a == b,
                        (a, b) => a == b,
                    }
            };
            let position = match self.devices.iter().position(same_key) {
                Some(p) => p,
                None => {
                    self.devices.push(Device {
                        host,
                        scope,
                        last: None,
                        joules: 0.0,
                    });
                    self.devices.len() - 1
                }
            };
            let device = &mut self.devices[position];
            let now_w = sanitize(watts);
            if let Some((t, prev_w)) = device.last {
                let dt = now.saturating_duration_since(t);
                if dt.is_zero() {
                    device.last = Some((t, now_w));
                    continue;
                }
                let secs = dt.as_secs_f64();
                device.joules += if dt > GAP_INTERPOLATE {
                    prev_w * secs
                } else {
                    0.5 * (prev_w + now_w) * secs
                };
            }
            device.last = Some((now, now_w));
        }
    }

    /// Lifetime joules of a GPU row, for tests.
    #[cfg(test)]
    pub fn gpu_joules(&self, uuid: &str) -> Option<f64> {
        self.devices.iter().find_map(|d| match &d.scope {
            Scope::Gpu { uuid: u, .. } if u == uuid => Some(d.joules),
            _ => None,
        })
    }

    /// The counter family as the energy exporter writes it, or an empty
    /// string while no device has reported power. GPU rows come first in
    /// index order, then CPU, then chassis (the real integrator iterates a
    /// hash map, so its row order is unspecified).
    pub fn render(&self) -> String {
        if self.devices.is_empty() {
            return String::new();
        }
        let mut out = format!(
            "# HELP {ENERGY_FAMILY} Cumulative energy consumption in Joules.\n# TYPE {ENERGY_FAMILY} counter\n"
        );
        let mut devices: Vec<&Device> = self.devices.iter().collect();
        devices.sort_by(|a, b| a.scope.cmp(&b.scope));
        for device in devices.into_iter().filter(|d| d.joules > 0.0) {
            let labels = match &device.scope {
                Scope::Gpu { index, uuid } => format!(
                    "host=\"{}\", scope=\"gpu\", gpu_index=\"{index}\", gpu_uuid=\"{uuid}\"",
                    device.host
                ),
                Scope::Cpu => format!("host=\"{}\", scope=\"cpu\"", device.host),
                Scope::Chassis => format!("host=\"{}\", scope=\"chassis\"", device.host),
            };
            out.push_str(&format!(
                "{ENERGY_FAMILY}{{{labels}}} {:.3}\n",
                device.joules
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(gpu_watts: &[f64], chassis: Option<f64>) -> String {
        let mut b = String::new();
        for (i, w) in gpu_watts.iter().enumerate() {
            b.push_str(&format!(
                "{GPU_POWER_FAMILY}{{gpu=\"G\", instance=\"n\", gpu_uuid=\"U{i}\", gpu_index=\"{i}\"}} {w:.3}\n"
            ));
        }
        if let Some(w) = chassis {
            b.push_str(&format!(
                "all_smi_chassis_power_watts{{hostname=\"n\", instance=\"n\"}} {w:.2}\n"
            ));
        }
        b
    }

    #[test]
    fn no_power_source_means_no_family() {
        let mut meter = EnergyMeter::default();
        meter.record("all_smi_gpu_utilization{gpu=\"G\"} 5\n", Instant::now());
        assert_eq!(meter.render(), "");
    }

    #[test]
    fn first_sample_renders_the_header_only() {
        let mut meter = EnergyMeter::default();
        meter.record(&body(&[100.0], None), Instant::now());
        let out = meter.render();
        assert!(out.contains("# TYPE all_smi_energy_consumed_joules_total counter\n"));
        assert!(
            !out.contains("all_smi_energy_consumed_joules_total{"),
            "{out}"
        );
    }

    #[test]
    fn integrates_the_served_power_like_the_exporter() {
        let mut meter = EnergyMeter::default();
        let t0 = Instant::now();
        meter.record(&body(&[100.0, 0.0], Some(100.0)), t0);
        meter.record(
            &body(&[120.0, 0.0], Some(120.0)),
            t0 + Duration::from_secs(3),
        );
        // 0.5 * (100 + 120) * 3 = 330 J, as `PowerIntegrator` computes it.
        assert_eq!(meter.gpu_joules("U0"), Some(330.0));
        // Beyond the gap threshold the last reading is held.
        meter.record(&body(&[0.0, 0.0], Some(0.0)), t0 + Duration::from_secs(23));
        assert_eq!(meter.gpu_joules("U0"), Some(330.0 + 120.0 * 20.0));
        let out = meter.render();
        assert!(out.contains(
            "all_smi_energy_consumed_joules_total{host=\"n\", scope=\"gpu\", gpu_index=\"0\", gpu_uuid=\"U0\"} 2730.000\n"
        ), "{out}");
        assert!(out.contains(
            "all_smi_energy_consumed_joules_total{host=\"n\", scope=\"chassis\"} 2730.000\n"
        ));
        // A device at zero watts has a key but no row, as in the exporter.
        assert!(!out.contains("gpu_uuid=\"U1\""), "{out}");
    }
}
