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

//! `nvidia.*` checks — NVML loadability, driver version, nvidia-smi
//! presence, MIG / vGPU / VISIBLE env knobs.

use std::time::Duration;

use crate::device::common::tool_path::NVIDIA_SMI;
use crate::device::platform_detection::has_nvidia;
use crate::device::readers::nvml_handle::probe_shared_nvml;
use crate::doctor::exec::{ExecOutput, try_exec};
use crate::doctor::types::{Check, CheckCtx, CheckResult};

static CHECKS: &[&Check] = &[
    &NVML_LOADABLE,
    &SMI_BINARY,
    &DRIVER_VERSION,
    &VISIBLE_ENV,
    &MIG_MODE,
];

pub fn checks() -> &'static [&'static Check] {
    CHECKS
}

static NVML_LOADABLE: Check = Check {
    id: "nvidia.nvml.loadable",
    title: "NVML library loadable",
    run: check_nvml_loadable,
};

static SMI_BINARY: Check = Check {
    id: "nvidia.smi.binary",
    title: "nvidia-smi binary",
    run: check_smi,
};

static DRIVER_VERSION: Check = Check {
    id: "nvidia.driver.version",
    title: "Driver version",
    run: check_driver_version,
};

static VISIBLE_ENV: Check = Check {
    id: "nvidia.env.visible_devices",
    title: "NVIDIA_VISIBLE_DEVICES / CUDA_VISIBLE_DEVICES",
    run: check_visible_env,
};

static MIG_MODE: Check = Check {
    id: "nvidia.mig.mode",
    title: "MIG mode",
    run: check_mig,
};

/// Why the NVIDIA checks stand down, phrased so it does not overclaim.
///
/// [`has_nvidia`] asks `nvidia-smi -L` on Windows and macOS, so a false
/// answer covers three states this function cannot separate: no NVIDIA
/// hardware at all, hardware whose driver cannot be reached, and on
/// Windows an unelevated shell, where `nvidia-smi` refuses with a
/// permission error before it ever reaches the driver. Naming all three
/// beats asserting the first, and the middle one is the reason this is a
/// skip rather than a pass.
fn nvidia_absent_reason() -> String {
    "no NVIDIA GPU visible to `nvidia-smi -L`; on Windows the same answer comes from an \
     unelevated shell or from an external GPU that is currently detached. Re-run elevated, \
     or with the GPU attached, if one is expected"
        .to_string()
}

fn check_nvml_loadable(_ctx: &CheckCtx) -> CheckResult {
    // A host with no NVIDIA GPU is not a broken host, and NVML failing to
    // initialise on one is not a defect worth an Error. `level_zero.init`
    // and `level_zero.devices` already take that position for Intel; this
    // brings NVIDIA into line, for the same reason given there: an absent
    // vendor stack degrades to reporting no device of that vendor rather
    // than breaking a run, so the worst honest verdict is not a failure.
    //
    // The state that forced the question: a machine whose only NVIDIA GPU
    // is external and currently detached, with the driver still installed.
    // Every NVML error became `Fail`, so `doctor` exited 2 on a healthy
    // host, and the error it printed was `NVML_ERROR_NO_PERMISSION`, which
    // sent the operator looking for an elevation problem that did not
    // exist. Elevated, the same machine reports the real condition: the
    // driver cannot be reached because there is no GPU behind it.
    if !has_nvidia() {
        return CheckResult::Skip(nvidia_absent_reason());
    }

    // Attempting NVML init is the cheapest authoritative test: if the
    // library is missing or the driver isn't usable, init fails with a
    // discriminator error. It goes through the process-wide handle the
    // readers use (#488), whose error displays the NVML text unchanged, so
    // the fix hints below still key on it. The probe ignores the readers'
    // back-off, so a failure cached minutes ago is not reported as current.
    match probe_shared_nvml() {
        Ok(_) => CheckResult::Pass("NVML initialised".to_string()),
        Err(e) => {
            let msg = e.to_string();
            let fix = Some(nvml_init_fix(&msg, cfg!(windows)).to_string());
            CheckResult::Fail(msg, fix)
        }
    }
}

/// What to do about a failed NVML init, judged by the text of the error.
fn nvml_init_fix(message: &str, windows: bool) -> &'static str {
    let message = message.to_lowercase();
    if message.contains("driver") {
        "install or update the NVIDIA driver (nvidia-driver-580+ recommended)"
    } else if message.contains("library") || message.contains("load") {
        if windows {
            "install the NVIDIA driver, which puts nvml.dll in System32 (older ones in \
             %ProgramFiles%\\NVIDIA Corporation\\NVSMI). It is not loaded from anywhere else"
        } else {
            "set LD_LIBRARY_PATH to include the directory containing libnvidia-ml.so.1"
        }
    } else {
        "re-run `nvidia-smi` manually for a more detailed driver error"
    }
}

/// Run the `nvidia-smi` the readers use; `None` when there is none.
fn run_nvidia_smi(args: &[&str]) -> Option<ExecOutput> {
    try_exec(
        &NVIDIA_SMI.resolve_str()?,
        args,
        Duration::from_millis(2_000),
    )
}

fn check_smi(_ctx: &CheckCtx) -> CheckResult {
    let path = match NVIDIA_SMI.resolve_str() {
        Some(p) => p,
        None => {
            return CheckResult::Skip("nvidia-smi not found (may not be a GPU host)".to_string());
        }
    };

    // The binary being installed says nothing about a GPU being present:
    // an NVIDIA driver survives its hardware being unplugged, which is the
    // ordinary state of a machine whose NVIDIA GPU is external. Report that
    // as a skip rather than running a command whose failure would be
    // reported as the host's fault.
    if !has_nvidia() {
        return CheckResult::Skip(format!(
            "{path} is installed but {}",
            nvidia_absent_reason()
        ));
    }

    match try_exec(&path, &["--version"], Duration::from_millis(2_000)) {
        Some(out) if out.success() => {
            let first = out
                .stdout
                .lines()
                .next()
                .unwrap_or("nvidia-smi found")
                .trim();
            CheckResult::Pass(format!("{first} ({path})"))
        }
        Some(out) if out.timed_out => CheckResult::Warn(
            format!("nvidia-smi at {path} timed out"),
            Some(
                "driver is likely hung; try `sudo rmmod nvidia_uvm nvidia_drm nvidia_modeset nvidia` and reload"
                    .to_string(),
            ),
        ),
        Some(out) => CheckResult::Fail(
            format!(
                "nvidia-smi at {path} returned status {}: {}",
                out.status,
                out.stderr.trim()
            ),
            Some("investigate with `nvidia-smi -q`".to_string()),
        ),
        None => CheckResult::Skip(format!("nvidia-smi at {path} could not be launched")),
    }
}

fn check_driver_version(_ctx: &CheckCtx) -> CheckResult {
    // Prefer /proc/driver/nvidia/version when available — doesn't spawn
    // a subprocess and is authoritative on Linux.
    #[cfg(target_os = "linux")]
    {
        if let Ok(s) = std::fs::read_to_string("/proc/driver/nvidia/version") {
            let first = s.lines().next().unwrap_or("").trim();
            if !first.is_empty() {
                return CheckResult::Pass(first.to_string());
            }
        }
    }

    // Fallback: ask nvidia-smi.
    match run_nvidia_smi(&[
        "--query-gpu=driver_version",
        "--format=csv,noheader,nounits",
    ]) {
        Some(out) if out.success() => {
            let v = out.stdout.lines().next().unwrap_or("").trim();
            if v.is_empty() {
                CheckResult::Skip("nvidia-smi returned empty driver_version".to_string())
            } else {
                CheckResult::Pass(v.to_string())
            }
        }
        Some(out) if out.timed_out => CheckResult::Warn(
            "nvidia-smi timed out while reading driver version".to_string(),
            Some("driver may be hung".to_string()),
        ),
        _ => CheckResult::Skip("nvidia-smi not available".to_string()),
    }
}

fn check_visible_env(_ctx: &CheckCtx) -> CheckResult {
    let cuda = std::env::var("CUDA_VISIBLE_DEVICES").ok();
    let nvidia = std::env::var("NVIDIA_VISIBLE_DEVICES").ok();
    let mut msgs = Vec::new();
    if let Some(v) = cuda.as_ref() {
        msgs.push(format!("CUDA_VISIBLE_DEVICES={v}"));
    }
    if let Some(v) = nvidia.as_ref() {
        msgs.push(format!("NVIDIA_VISIBLE_DEVICES={v}"));
    }
    if msgs.is_empty() {
        return CheckResult::Pass("no GPU visibility restrictions".to_string());
    }

    // Heuristic warning: if CUDA_VISIBLE_DEVICES is literally empty or "-1",
    // CUDA will hide every GPU — a common foot-gun.
    if cuda.as_deref() == Some("") || cuda.as_deref() == Some("-1") {
        return CheckResult::Warn(
            msgs.join(", "),
            Some(
                "CUDA_VISIBLE_DEVICES is set to a value that hides every GPU; unset or list indices"
                    .to_string(),
            ),
        );
    }
    CheckResult::Pass(msgs.join(", "))
}

fn check_mig(_ctx: &CheckCtx) -> CheckResult {
    // Ask nvidia-smi directly so we don't need NVML's MIG support paths.
    match run_nvidia_smi(&["--query-gpu=mig.mode.current", "--format=csv,noheader"]) {
        Some(out) if out.success() => {
            let modes: Vec<&str> = out.stdout.lines().map(|l| l.trim()).collect();
            if modes.is_empty() {
                return CheckResult::Skip("no MIG info reported".to_string());
            }
            let enabled = modes
                .iter()
                .filter(|m| m.eq_ignore_ascii_case("Enabled"))
                .count();
            let disabled = modes.len() - enabled;
            if enabled == 0 {
                CheckResult::Pass("MIG disabled on all GPUs".to_string())
            } else {
                CheckResult::Pass(format!(
                    "MIG enabled on {enabled} / {} GPUs (disabled on {disabled})",
                    modes.len()
                ))
            }
        }
        Some(out) if out.timed_out => CheckResult::Warn(
            "nvidia-smi MIG query timed out".to_string(),
            Some("driver may be hung".to_string()),
        ),
        _ => CheckResult::Skip("nvidia-smi not available for MIG query".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::nvml_init_fix;

    #[test]
    fn a_missing_nvml_gets_the_advice_for_the_platform() {
        let missing = nvml_wrapper::error::NvmlError::LibraryNotFound.to_string();
        assert!(nvml_init_fix(&missing, false).contains("LD_LIBRARY_PATH"));
        let windows = nvml_init_fix(&missing, true);
        assert!(windows.contains("System32") && windows.contains("NVSMI"));
        assert!(!windows.contains("LD_LIBRARY_PATH"));
    }
}
