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

//! Dynamic loading of the Level Zero loader library and one-shot
//! runtime initialisation. Split out of `intel_gpu_level_zero.rs` so
//! the public API surface stays small and the loader internals can be
//! exercised by unit tests without pulling in the refresh code path.

use super::api::{LoadedLibrary, LzApi};
use super::ffi;
use crate::device::readers::common_cache::RetryGate;
use libloading::Library;
use once_cell::sync::OnceCell;
use std::collections::{BTreeSet, HashMap};
use std::ffi::c_void;
use std::sync::{Mutex, MutexGuard, Once, PoisonError};
use std::time::{Duration, Instant};
use tracing::{debug, warn};

pub use super::api::try_load_library;

/// Upper bound on any driver-reported handle / device / domain count
/// we will allocate a buffer for. Mirrors the
/// [`MAX_DEVICES`](crate::device::readers::common_cache::MAX_DEVICES)
/// cap used by the generic device-cache layer. A buggy or hostile
/// driver returning `u32::MAX` here would otherwise trigger a ~32 GiB
/// allocation when the count is fed into `vec![ptr; count]`; capping
/// turns that into a bounded warning and a partial enumeration.
///
/// Real Intel hardware reports ~6 engines plus a handful of power
/// domains per card, so hitting this cap in production is essentially
/// impossible — it is a DoS guard, not a tuning knob.
pub(crate) const MAX_L0_HANDLES: usize = 256;

/// Clamp a driver-reported `u32` count to [`MAX_L0_HANDLES`] and emit a
/// warning (only the first time the cap is hit per process) so an
/// operator notices a misbehaving driver. Returns the capped count as
/// `(usize, u32)` — the `usize` sizes the Vec, the `u32` is what we
/// pass back into the second "fill" call of the count-then-buffer
/// idiom.
pub(crate) fn cap_handle_count(reported: u32, what: &'static str) -> (usize, u32) {
    let safe = (reported as usize).min(MAX_L0_HANDLES);
    if (reported as usize) > MAX_L0_HANDLES {
        L0_CAP_WARN.call_once(|| {
            warn!(
                "Level Zero: driver reported {reported} {what}, capping at {MAX_L0_HANDLES}; \
                 further over-cap counts will be silently truncated"
            );
        });
    }
    (safe, safe as u32)
}

/// One-shot latch around the cap-hit warning so we don't spam the log
/// every refresh tick if a host genuinely exceeds the cap.
static L0_CAP_WARN: Once = Once::new();

// Library search paths. We try the SONAME first (so the dynamic linker
// can do its usual search), then a small set of well-known absolute
// paths. dlopen handles `LD_LIBRARY_PATH`
// itself when the SONAME-only forms are passed.
#[cfg(target_os = "linux")]
pub(crate) const LIBZE_PATHS: &[&str] = &[
    "libze_loader.so.1",
    "libze_loader.so",
    "/usr/lib/x86_64-linux-gnu/libze_loader.so.1",
    "/usr/lib/x86_64-linux-gnu/libze_loader.so",
    "/usr/lib64/libze_loader.so.1",
    "/usr/lib64/libze_loader.so",
    "/usr/local/lib/libze_loader.so.1",
];

#[cfg(target_os = "windows")]
pub(crate) const LIBZE_PATHS: &[&str] = &[
    // Looked up in System32 only (`api::open_loader`), where the Intel
    // graphics driver installs it.
    "ze_loader.dll",
];

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub(crate) const LIBZE_PATHS: &[&str] = &[];

/// Legacy Sysman initialisation environment key. Newer loaders expose
/// `zesInit`; older ones require `ZES_ENABLE_SYSMAN=1` **before** the
/// first `zeInit` call. See
/// <https://oneapi-src.github.io/level-zero-spec/level-zero/latest/sysman/PROG.html#using-sysman>.
///
/// The CLI binary sets this at process start for legacy runtime
/// compatibility. Library callers can either call `zesInit` through a
/// modern loader (handled automatically here) or set this environment
/// variable before starting threads / invoking all-smi.
pub(crate) const SYSMAN_ENV_KEY: &str = "ZES_ENABLE_SYSMAN";

/// One-shot env-var injector used only by callers that can prove they
/// are still in process startup.
static SYSMAN_ENV_INIT: Once = Once::new();

/// Enable Sysman for legacy Level Zero loaders that do not export
/// `zesInit`.
///
/// Modern loaders are initialised through `zesInit` in
/// [`initialize_runtime`], so this function exists only to preserve
/// compatibility with older Intel runtimes that still require the
/// environment-variable path.
///
/// # Safety
///
/// Must be called during single-threaded process startup, before any
/// other thread can concurrently read or mutate the process
/// environment. This is why the CLI calls it from `main()` before
/// constructing a Tokio runtime or spawning signal-handler tasks.
pub unsafe fn prepare_sysman_env_for_legacy_runtime() {
    SYSMAN_ENV_INIT.call_once(|| {
        // SAFETY: upheld by this function's contract.
        unsafe {
            if std::env::var_os(SYSMAN_ENV_KEY).is_none() {
                std::env::set_var(SYSMAN_ENV_KEY, "1");
            }
        }
    });
}

/// The process-wide runtime. First caller pays the dlopen +
/// `zeInit` + driver/device enumeration cost; later callers reuse the
/// cached [`LzRuntime`]. Holds the stage that failed while there is no
/// runtime, the typical case on a host without the Intel L0 loader.
/// [`reenumerate`] refreshes the content.
static LZ_RUNTIME: OnceCell<Mutex<Result<LzRuntime, LevelZeroInit>>> = OnceCell::new();

/// Replaces [`LIBZE_PATHS`] in a test.
static TEST_PATHS: OnceCell<&'static [&'static str]> = OnceCell::new();

fn loader_paths() -> &'static [&'static str] {
    TEST_PATHS.get().copied().unwrap_or(LIBZE_PATHS)
}

/// Look for the loader at `paths` only, so that a test can add it later on a
/// host that has a real one installed. Must run before the first use.
///
/// # Safety
///
/// A library found there is loaded, which runs its initialisers. It must be a
/// Level Zero loader.
#[doc(hidden)]
pub unsafe fn set_loader_paths_for_test(paths: &'static [&'static str]) {
    let _ = TEST_PATHS.set(paths);
}

/// Spaces the enumerations, the first one included.
static REENUMERATE_GATE: RetryGate = RetryGate::new();

/// Longest delay between attempts to load a runtime that is not there.
const INIT_MAX_BACKOFF: Duration = Duration::from_secs(3600);

/// Which stage of [`initialize_runtime`] the process actually reached.
///
/// Every one of these is a `None` from `with_runtime`'s point of view, and
/// they have four different remedies. Collapsing them was fine while the
/// only consumer was a metric that silently fell back to sysfs or WMI;
/// `all-smi doctor` has to tell an operator which one happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LevelZeroInit {
    /// No entry in [`LIBZE_PATHS`] loaded with every mandatory symbol.
    LoaderMissing,
    /// The loader exports no `zesInit` and `ZES_ENABLE_SYSMAN=1` was not
    /// set before `zeInit`, so Sysman cannot be reached at all.
    SysmanUnavailable,
    /// `zeInit` returned the carried non-success `ze_result_t`.
    ZeInitFailed(i32),
    /// `zesInit` returned the carried non-success `ze_result_t`.
    ZesInitFailed(i32),
    /// Initialisation completed. Says nothing about how many devices were
    /// found; see [`LevelZeroProbe::device_count`].
    Ok,
}

impl LevelZeroInit {
    /// Whether another attempt in this process can end differently.
    ///
    /// The Linux loader keeps the result of its first `zeInit`, and stays
    /// mapped after it is closed, so only a loader that was not there yet is
    /// worth looking for again. Whether that holds on Windows is not known.
    fn is_worth_retrying(self) -> bool {
        self == Self::LoaderMissing || cfg!(target_os = "windows")
    }
}

/// How Sysman was enabled, recorded only when initialisation succeeded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SysmanRoute {
    /// Modern loader: `zesInit` resolved and returned success.
    ZesInit,
    /// Legacy loader: no `zesInit` symbol, `ZES_ENABLE_SYSMAN=1` was
    /// already in the environment when `zeInit` ran.
    LegacyEnvVar,
}

/// What one process learned about the Level Zero runtime, recorded as
/// [`initialize_runtime`] ran rather than re-derived afterwards.
#[derive(Debug, Clone)]
pub struct LevelZeroProbe {
    /// Every candidate this target would try, in order.
    pub searched_paths: &'static [&'static str],
    /// The entry that loaded with all mandatory symbols resolved.
    pub loaded_path: Option<&'static str>,
    pub init: LevelZeroInit,
    pub sysman_route: Option<SysmanRoute>,
    pub device_count: usize,
    /// Canonical BDFs, sorted. Same source as `enumerated_pci_bdfs`.
    pub device_bdfs: Vec<String>,
}

/// Stages recorded during the first initialisation this process performs.
///
/// Written exactly once, from inside [`initialize_runtime`]; a retry by
/// [`reenumerate`] does not change it. A diagnostic that ran its own `dlopen`
/// and `zeInit` would be a second code path, free to drift from the one
/// that actually decides whether metrics appear.
static LZ_INIT_RECORD: OnceCell<(Option<&'static str>, LevelZeroInit, Option<SysmanRoute>)> =
    OnceCell::new();

fn record_init(loaded_path: Option<&'static str>, init: LevelZeroInit, route: Option<SysmanRoute>) {
    // `set` fails when an earlier initialisation already recorded; the first
    // outcome stands. Ignoring the error keeps this a pure side-channel that
    // cannot alter the caller.
    let _ = LZ_INIT_RECORD.set((loaded_path, init, route));
}

/// Initialise if it has not happened yet, then report what each stage did.
///
/// Triggering initialisation is deliberate: on a host that has not touched
/// an Intel GPU this is the call that answers whether the runtime would
/// work at all, which is the entire question a diagnostic is asked.
pub fn probe() -> LevelZeroProbe {
    let device_bdfs = super::enumerated_pci_bdfs();
    let (loaded_path, init, sysman_route) =
        LZ_INIT_RECORD
            .get()
            .copied()
            .unwrap_or((None, LevelZeroInit::LoaderMissing, None));
    LevelZeroProbe {
        searched_paths: loader_paths(),
        loaded_path,
        init,
        sysman_route,
        device_count: device_bdfs.len(),
        device_bdfs,
    }
}

/// Result of the first successful library load + `zeInit`.
pub(crate) struct LzRuntime {
    /// Keep the `libloading::Library` alive for the lifetime of the
    /// process — leak intentional. Function pointers extracted from it
    /// remain valid only while the library is loaded.
    _library: Library,
    /// Function-pointer table, populated once and reused per call.
    pub(crate) api: LzApi,
    /// Map from canonical PCI BDF string (`"DDDD:BB:DD.F"`) to the L0
    /// device handle for that card, from the last enumeration. Lookups
    /// during refresh are O(1).
    pub(crate) devices_by_pci: HashMap<String, zes_device_handle_t_send>,
    /// Every BDF any enumeration has reported, sorted. See
    /// [`super::bdfs_for_cards`].
    pub(crate) known_bdfs: BTreeSet<String>,
    /// Counts the enumerations from 1. A handle resolved under an earlier
    /// generation must not be used again.
    pub(crate) generation: u64,
}

unsafe impl Send for LzRuntime {}
unsafe impl Sync for LzRuntime {}

/// Wrapper around an `ffi::zes_device_handle_t` opaque pointer that
/// satisfies `Send + Sync`. The L0 spec documents that opaque handles
/// can be passed to Sysman entry points from any thread; we serialise
/// per-engine / per-power activity reads at a higher layer via the
/// per-card `Mutex` around `LevelZeroState`.
#[derive(Clone, Copy)]
pub(crate) struct zes_device_handle_t_send(pub(crate) ffi::zes_device_handle_t);
unsafe impl Send for zes_device_handle_t_send {}
unsafe impl Sync for zes_device_handle_t_send {}

impl std::fmt::Debug for zes_device_handle_t_send {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("zes_device_handle_t_send")
            .field(&(self.0 as usize))
            .finish()
    }
}

/// Lazy-initialised Level Zero runtime, locked. The first caller pays the
/// cost of dlopen + `zeInit` + driver/device enumeration.
///
/// A panic while the lock was held leaves either the old or the new runtime,
/// both usable, so a poisoned lock is not an error.
fn lock_runtime() -> MutexGuard<'static, Result<LzRuntime, LevelZeroInit>> {
    LZ_RUNTIME
        .get_or_init(|| {
            let runtime = initialize_runtime();
            schedule_next(Instant::now(), runtime.is_ok());
            Mutex::new(runtime)
        })
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Block [`reenumerate`] after an attempt at `now`: for a fixed interval once
/// the runtime is loaded, and with a growing delay while it is not.
fn schedule_next(now: Instant, loaded: bool) {
    if loaded {
        REENUMERATE_GATE.clear();
        REENUMERATE_GATE.fail(now, super::REENUMERATE_INTERVAL);
    } else {
        REENUMERATE_GATE.fail_with_backoff(now, super::REENUMERATE_INTERVAL, INIT_MAX_BACKOFF);
    }
}

/// Look for the devices again, unless that was done too recently.
///
/// A loaded runtime is enumerated again without another `dlopen` or
/// `zeInit`, and every card then binds anew at its next refresh, because the
/// generation changes. An enumeration that finds nothing where devices were
/// known changes nothing: a card that still answers keeps its handles. A
/// loader that was missing is looked for again.
///
/// Takes the runtime lock, so it must not be called from inside
/// [`with_runtime`].
pub(crate) fn reenumerate(now: Instant) {
    if REENUMERATE_GATE.is_blocked(now) {
        return;
    }
    let mut guard = lock_runtime();
    // Another card may have done it while this one waited for the lock.
    if REENUMERATE_GATE.is_blocked(now) {
        return;
    }
    match guard.as_mut() {
        Ok(runtime) => {
            let devices = enumerate_devices(&runtime.api);
            debug!("Level Zero: enumerated again, {} device(s)", devices.len());
            if !devices.is_empty() || runtime.devices_by_pci.is_empty() {
                runtime.known_bdfs.extend(devices.keys().cloned());
                runtime.devices_by_pci = devices;
                runtime.generation += 1;
            }
        }
        Err(failed) if failed.is_worth_retrying() => *guard = initialize_runtime(),
        Err(failed) => {
            static WARNED: Once = Once::new();
            WARNED.call_once(|| {
                warn!(
                    "Level Zero did not initialise ({failed:?}); Intel GPU readings from it stay \
                     unavailable until all-smi is restarted"
                );
            });
        }
    }
    schedule_next(now, guard.is_ok());
}

/// Convenience wrapper used by callers that just want to run a closure
/// against the runtime, treating any layer of initialisation failure
/// as "L0 unavailable" → returns `None`.
pub(crate) fn with_runtime<R>(f: impl FnOnce(&LzRuntime) -> R) -> Option<R> {
    lock_runtime().as_ref().ok().map(f)
}

fn initialize_runtime() -> Result<LzRuntime, LevelZeroInit> {
    // Try every candidate path until one loads and resolves all
    // symbols. A failure here is the normal case on a host without the
    // L0 runtime — we log at debug, never warn or error.
    let mut loaded: Option<LoadedLibrary> = None;
    let mut loaded_path: Option<&'static str> = None;
    for path in loader_paths() {
        // SAFETY: see `try_load_library`'s safety contract — we only
        // load canonical Level Zero loader paths.
        if let Some(lib) = unsafe { try_load_library(path) } {
            debug!("Level Zero: loaded {path}");
            loaded = Some(lib);
            loaded_path = Some(path);
            break;
        }
    }
    let Some(loaded) = loaded else {
        record_init(None, LevelZeroInit::LoaderMissing, None);
        return Err(LevelZeroInit::LoaderMissing);
    };

    let api = loaded.api;
    let sysman_env_enabled = std::env::var(SYSMAN_ENV_KEY)
        .map(|v| v == "1")
        .unwrap_or(false);
    if api.zes_init.is_none() && !sysman_env_enabled {
        debug!(
            "Level Zero: loader does not expose zesInit and {SYSMAN_ENV_KEY}=1 was not set before zeInit; degrading"
        );
        record_init(loaded_path, LevelZeroInit::SysmanUnavailable, None);
        return Err(LevelZeroInit::SysmanUnavailable);
    }

    // SAFETY: api function pointers were resolved from the library
    // above and `lib` is still alive (we own it). Their C signatures
    // match the typedefs in `ffi`.
    let init_res = unsafe { (api.ze_init)(ffi::ZE_INIT_FLAG_DEFAULT) };
    if init_res != ffi::ZE_RESULT_SUCCESS {
        debug!("Level Zero: zeInit returned {init_res}; degrading");
        record_init(loaded_path, LevelZeroInit::ZeInitFailed(init_res), None);
        return Err(LevelZeroInit::ZeInitFailed(init_res));
    }

    if let Some(zes_init) = api.zes_init {
        // SAFETY: optional symbol was resolved from the same live
        // Level Zero loader as the other function pointers. The spec
        // allows calling `zesInit` before or after `zeInit`, but it
        // must happen before any other Sysman function.
        let sysman_res = unsafe { (zes_init)(ffi::ZE_INIT_FLAG_DEFAULT) };
        if sysman_res != ffi::ZE_RESULT_SUCCESS {
            debug!("Level Zero: zesInit returned {sysman_res}; degrading");
            record_init(loaded_path, LevelZeroInit::ZesInitFailed(sysman_res), None);
            return Err(LevelZeroInit::ZesInitFailed(sysman_res));
        }
    }

    // Which route got us here decides the remediation when a later
    // upgrade removes the environment variable from the operator's setup.
    let route = if api.zes_init.is_some() {
        SysmanRoute::ZesInit
    } else {
        SysmanRoute::LegacyEnvVar
    };
    record_init(loaded_path, LevelZeroInit::Ok, Some(route));

    let devices_by_pci = enumerate_devices(&api);
    if devices_by_pci.is_empty() {
        debug!("Level Zero: zeInit succeeded but no devices visible to L0");
    }

    Ok(LzRuntime {
        _library: loaded.library,
        api,
        known_bdfs: devices_by_pci.keys().cloned().collect(),
        devices_by_pci,
        generation: 1,
    })
}

/// Walk every L0 driver and every device under each driver. Returns a
/// map from canonical PCI BDF (`"DDDD:BB:DD.F"`) to the device handle.
/// Errors at any level are downgraded: a driver that fails to
/// enumerate devices contributes zero entries instead of failing the
/// whole walk.
fn enumerate_devices(api: &LzApi) -> HashMap<String, zes_device_handle_t_send> {
    let mut out = HashMap::new();

    let mut driver_count: u32 = 0;
    // SAFETY: pointer is non-null and writable; null buffer is the
    // documented "count-only" mode.
    let r = unsafe { (api.ze_driver_get)(&mut driver_count, std::ptr::null_mut()) };
    if r != ffi::ZE_RESULT_SUCCESS || driver_count == 0 {
        debug!("Level Zero: zeDriverGet returned {r}, count {driver_count}");
        return out;
    }
    // Cap the driver-reported count to MAX_L0_HANDLES before sizing
    // the Vec — see `cap_handle_count` for the DoS rationale.
    let (drivers_cap, mut driver_count) = cap_handle_count(driver_count, "drivers");
    let mut drivers: Vec<ffi::ze_driver_handle_t> =
        vec![std::ptr::null_mut::<c_void>(); drivers_cap];
    // SAFETY: drivers vec is sized exactly to driver_count (capped).
    let r = unsafe { (api.ze_driver_get)(&mut driver_count, drivers.as_mut_ptr()) };
    if r != ffi::ZE_RESULT_SUCCESS {
        debug!("Level Zero: zeDriverGet (fill) returned {r}");
        return out;
    }
    // The driver writes back the actual number of entries populated;
    // truncate so we never iterate past the populated prefix.
    drivers.truncate((driver_count as usize).min(drivers_cap));

    for driver in drivers.iter().copied() {
        if driver.is_null() {
            continue;
        }
        let mut dev_count: u32 = 0;
        // SAFETY: per spec — null buffer = count-only.
        let r = unsafe { (api.ze_device_get)(driver, &mut dev_count, std::ptr::null_mut()) };
        if r != ffi::ZE_RESULT_SUCCESS || dev_count == 0 {
            continue;
        }
        // Cap the driver-reported count before allocating; see
        // `cap_handle_count` for the DoS rationale.
        let (devices_cap, mut dev_count) = cap_handle_count(dev_count, "devices");
        let mut devices: Vec<ffi::ze_device_handle_t> =
            vec![std::ptr::null_mut::<c_void>(); devices_cap];
        // SAFETY: devices vec is sized exactly to dev_count (capped).
        let r = unsafe { (api.ze_device_get)(driver, &mut dev_count, devices.as_mut_ptr()) };
        if r != ffi::ZE_RESULT_SUCCESS {
            continue;
        }
        devices.truncate((dev_count as usize).min(devices_cap));
        for device in devices.iter().copied() {
            if device.is_null() {
                continue;
            }
            let mut props = ffi::zes_pci_properties_t::default();
            // SAFETY: props is fully initialised with the spec-correct
            // stype/pnext; the driver populates the remaining fields.
            let r = unsafe { (api.zes_device_pci_get_properties)(device, &mut props) };
            if r != ffi::ZE_RESULT_SUCCESS {
                continue;
            }
            let bdf = format_pci_bdf(&props.address);
            out.insert(bdf, zes_device_handle_t_send(device));
        }
    }

    out
}

/// Format a PCI address as `"DDDD:BB:DD.F"` (lowercase hex) — matches
/// the layout Linux sysfs exposes via `/sys/bus/pci/devices/*` so the
/// per-card readers can perform a string equality lookup.
pub(crate) fn format_pci_bdf(addr: &ffi::zes_pci_address_t) -> String {
    format!(
        "{:04x}:{:02x}:{:02x}.{:x}",
        addr.domain, addr.bus, addr.device, addr.function
    )
}

/// Normalise the PCI bus string we get from sysfs / WMI to the format
/// produced by [`format_pci_bdf`] so map lookups succeed regardless of
/// case differences across kernels.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))] // Only the Linux reader uses it.
pub fn normalise_pci_bdf(raw: &str) -> String {
    raw.to_ascii_lowercase()
}
