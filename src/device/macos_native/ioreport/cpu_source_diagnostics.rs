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

//! Short hardware diagnostic for the CPU rail's two sources (issue #549), run
//! by hand on a real Mac:
//!
//! ```text
//! cargo test --lib ioreport_cpu_source_diagnostics -- --ignored --nocapture
//! ```
//!
//! About 25 s, at most four busy threads. For each load it prints, once per
//! second through the same [`IOReport`] path the manager uses, what the CPU
//! rail reports and from which source, whether the `Energy Model` counters
//! are being published and how old their stamps are, and the PMP estimate.
//! The four-thread load also prints one raw histogram window, in the format
//! of the `*_pmp_histogram.tsv` fixtures.
//! It ends with what a sample of each subscription costs. Unlike
//! `ioreport_energy_diagnostics` it opens no unfiltered subscription.

use super::*;
use crate::device::macos_native::energy::EnergyRail;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const LOADS: [usize; 4] = [0, 1, 2, 4];
const TICKS_PER_LOAD: usize = 5;
const COST_SAMPLES: usize = 8;

/// Stamp age of every CPU channel in the tracker's view of a fresh sample.
fn cpu_stamp_ages(sample: CFDictionaryRef) -> String {
    let now_ns = mach_now_ns();
    let ages: Vec<String> = energy_observations(sample)
        .iter()
        .filter(|obs| classify_energy_channel(&obs.channel) == Some(EnergyRail::Cpu))
        .map(|obs| {
            let age = obs.timestamp_ns.map_or("no stamp".to_string(), |ts| {
                format!("{:.1}s old", now_ns.saturating_sub(ts) as f64 / 1e9)
            });
            format!("{} {}{} {age}", obs.channel, obs.value, obs.unit)
        })
        .collect();
    if ages.is_empty() {
        "no CPU channel".to_string()
    } else {
        ages.join(", ")
    }
}

/// A reading in watts for a diagnostic line.
pub(super) fn watts(value: Option<f64>) -> String {
    value.map_or_else(|| "none".to_string(), |w| format!("{w:.2}W"))
}

/// CPU time this process has used so far.
fn process_cpu_time() -> Duration {
    // SAFETY: `usage` is a valid, writable `rusage`, and all-zero is one.
    let usage = unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut usage);
        usage
    };
    let part = |t: libc::timeval| {
        Duration::from_secs(t.tv_sec as u64) + Duration::from_micros(t.tv_usec as u64)
    };
    part(usage.ru_utime) + part(usage.ru_stime)
}

/// Mean wall and CPU time of `COST_SAMPLES` calls, 500 ms apart.
fn sample_cost(mut call: impl FnMut()) -> String {
    let (mut wall, mut cpu) = (Duration::ZERO, Duration::ZERO);
    for _ in 0..COST_SAMPLES {
        std::thread::sleep(Duration::from_millis(500));
        let (started, cpu_before) = (Instant::now(), process_cpu_time());
        call();
        wall += started.elapsed();
        cpu += process_cpu_time().saturating_sub(cpu_before);
    }
    let mean_ms = |total: Duration| total.as_secs_f64() * 1e3 / COST_SAMPLES as f64;
    format!("{:.2} ms wall, {:.2} ms CPU", mean_ms(wall), mean_ms(cpu))
}

/// One 2 s window as `group<TAB>channel<TAB>state<TAB>before<TAB>after`.
fn print_window(source: &PmpSource) {
    let PmpSource::Open(open) = source else {
        return;
    };
    let (_, from_ns, before) = open.read();
    std::thread::sleep(Duration::from_secs(2));
    let (_, to_ns, after) = open.read();
    println!("# window {} ns", to_ns.saturating_sub(from_ns));
    for (from, to) in before.iter().zip(&after) {
        for ((label, start), (_, end)) in from.states.iter().zip(&to.states) {
            println!("W\t{}\t{}\t{label}\t{start}\t{end}", to.group, to.channel);
        }
    }
}

#[test]
#[ignore = "hardware diagnostic; run by hand with --ignored --nocapture"]
fn ioreport_cpu_source_diagnostics() {
    let Ok(mut report) = IOReport::new() else {
        println!("IOReport is unavailable on this host; nothing to report");
        return;
    };
    // Sampled beside the real source so the estimate shows on a host whose
    // counters are live, where the real one stays closed.
    let mut reference = PmpSource::default();
    let opening = Instant::now();
    reference.sample();
    println!(
        "# PMP histogram {} on this host; first use took {:.1} ms",
        match reference {
            PmpSource::Open(_) => "present",
            _ => "absent",
        },
        opening.elapsed().as_secs_f64() * 1e3
    );

    for threads in LOADS {
        let stop = Arc::new(AtomicBool::new(false));
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    let mut x = 1.0_f64;
                    while !stop.load(Ordering::Relaxed) {
                        x = std::hint::black_box(x * 1.000_000_1 + 1e-9);
                    }
                })
            })
            .collect();
        for tick in 0..TICKS_PER_LOAD {
            let Ok(sample) = report.take_sample() else {
                println!("sample failed");
                continue;
            };
            let ages = cpu_stamp_ages(sample);
            // SAFETY: the +1 reference `take_sample` returned, released once.
            unsafe { CFRelease(sample as *const c_void) };
            reference.sample();
            println!(
                "threads={threads} tick={tick} cpu={} source={:?} | energy model {} quiet={} [{ages}] | pmp {} | gpu={} ane={} dram={} package={}",
                watts(report.energy_readings().cpu),
                report.cpu_source,
                watts(report.energy.readings().cpu),
                report.energy.cpu_rail_is_quiet(),
                watts(reference.watts()),
                watts(report.energy_readings().gpu),
                watts(report.energy_readings().ane),
                watts(report.energy_readings().dram),
                watts(report.energy_readings().package()),
            );
            std::thread::sleep(Duration::from_secs(1));
        }
        if threads == LOADS[LOADS.len() - 1] {
            print_window(&reference);
        }
        stop.store(true, Ordering::Relaxed);
        for worker in workers {
            let _ = worker.join();
        }
    }

    let main = sample_cost(|| {
        // SAFETY: both pointers are owned by `report`; the +1 sample is
        // null-checked and released here.
        unsafe {
            let sample = IOReportCreateSamples(report.subscription, report.channels, ptr::null());
            if !sample.is_null() {
                CFRelease(sample as *const c_void);
            }
        }
    });
    println!("# main subscription sample: {main}");
    if matches!(reference, PmpSource::Open(_)) {
        let pmp = sample_cost(|| {
            reference.sample();
        });
        println!("# PMP sample including parsing: {pmp}");
    }
}
