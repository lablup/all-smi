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

//! Intel client GPU reader for Linux using sysfs
//!
//! Enumerates Intel **client** GPUs — both discrete Intel Arc (A-series /
//! B-series "Battlemage") and integrated graphics (Iris Xe, Xe-LPG, Arc iGPU
//! on Core Ultra / Meteor Lake) — by walking `/sys/class/drm/card*` for
//! devices whose vendor is `0x8086` and whose driver is `i915` or `xe`.
//!
//! Surfaces device identity, memory, frequency, temperature, power,
//! and utilization. Engine-busy is delta-computed from
//! sysfs counters by [`super::intel_gpu_engine`]: `max(render,
//! compute)` becomes `GpuInfo.utilization`, the per-class breakdown
//! lands in `detail["Engine: <class>"]`. The first refresh per card
//! is a seeding call returning `0.0`; real values appear from the
//! second refresh. When the kernel exposes no engine counters,
//! `detail["Utilization"]` carries the note in
//! `intel_gpu_engine::ENGINE_UNAVAILABLE_NOTE`. Xe cards then fall back to
//! GT active residency derived from `gtidle/idle_residency_ms`; the PMU
//! fallback remains deferred. Intel client GPUs have no MIG/vGPU equivalent.
//!
//! ## Memory semantics
//!
//! Discrete GPUs report dedicated VRAM via `device/mem_info_vram_total`
//! (i915) or `device/tile0/vram0/total_bytes` (xe). Integrated GPUs have no
//! dedicated VRAM, so the reader records `total_memory = 0` and explains that
//! memory is shared system memory.
//!
//! On xe kernels that predate `tile0/vram0/*` (Battlemage before 6.14)
//! the total falls back to the PCI BAR2 size when Resizable BAR makes
//! the BAR span the whole VRAM, and `used_memory` falls back to a
//! per-card sum of `drm-resident-vram0` from process fdinfo.

#[cfg(feature = "cli")]
use crate::common::paths::cache_dir;
#[cfg(feature = "cli")]
use crate::common::secure_write::{create_trusted_dir, ensure_trusted_dir, write_atomic_secure};
use crate::device::GpuReader;
use crate::device::readers::common_cache::{
    COALESCE_WINDOW, CoalescedSlot, DeviceStaticInfo, MAX_DEVICES,
};
use crate::device::readers::intel_gpu_engine::{
    EngineState, apply_engine_readout, refresh_with_lock,
};
use crate::device::readers::intel_gpu_fdinfo::{
    DrmFdRecord, DrmPidCache, build_intel_drm_basenames, fold_process_usage, fold_vram_by_card,
    intel_gpu_rows_from_usages, intel_process_infos_from_usages, scan_intel_drm_fds_cached,
};
use crate::device::readers::intel_gpu_gtidle::{
    GtidleState, apply_fallback as apply_gtidle_fallback,
};
use crate::device::readers::intel_gpu_names::{
    classify_intel_architecture, resolve_intel_gpu_name,
};
use crate::device::readers::intel_gpu_sysfs::{
    MemoryVariant, has_nonzero_u64, list_hwmon_dirs, read_energy_uj_in, read_fan_rpm_in,
    read_frequency_mhz, read_memory_bytes, read_power_watts_in, read_resource2_total_bytes,
    read_temperature_celsius_in,
};
use crate::device::types::{GpuInfo, MAX_GPU_FAN_RPM, ProcessInfo};
use crate::utils::get_hostname;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

// GPU metric validation constants — Intel client GPUs are smaller than
// datacenter accelerators, so we use tighter caps than the AMD reader.
// These prevent obviously bogus driver values (e.g. an integer parse
// glitch returning u32::MAX) from poisoning consumers.
const MAX_GPU_POWER_WATTS: f64 = 750.0; // largest Arc Pro variants stay <250W
const MAX_GPU_TEMP_CELSIUS: u32 = 125; // package max across i915/xe
const MAX_GPU_FREQ_MHZ: u32 = 5000;
const MAX_GPU_MEMORY_BYTES: u64 = 96 * 1024 * 1024 * 1024; // 96GB headroom
const MAX_GPU_UTILIZATION: f64 = 100.0; // Engine-busy is clamped to 100% per engine

/// Minimum interval between energy-cache file writes. The file cache
/// only bridges one-shot `snapshot` invocations (staleness tolerance is
/// one hour), so a continuous 1 s sampling loop has no reason to
/// rewrite and fsync the file on every tick. 60 s matches the energy
/// WAL flush cadence in [`crate::metrics::energy_wal`].
const ENERGY_CACHE_WRITE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

// Per-card sysfs anchor.  We hold the absolute card path (e.g.
// `/sys/class/drm/card0`) plus a one-time-cached identity (the name and
// `detail` map) so subsequent refreshes only re-read the dynamic counters.
struct IntelGpuCard {
    /// Card index as exposed by the kernel (`0` for `card0`, …). Used for
    /// stable UUIDs when no PCI bus identifier is available.
    index: u32,
    /// Absolute path to `/sys/class/drm/cardN`.
    card_path: PathBuf,
    /// Driver name (`i915` or `xe`). Empty when the driver symlink could
    /// not be resolved — in that case the reader still emits the GPU but
    /// skips xe-only or i915-only paths.
    driver: String,
    /// PCI device identifier (numeric `device` value, e.g. `0xE20B`).
    device_id: u32,
    /// Classification populated at construction time.
    variant: MemoryVariant,
    /// Cached static info (name + base `detail` map). Filled on first
    /// `get_gpu_info` call so that `IntelGpuReader::new` stays cheap.
    static_info: OnceLock<DeviceStaticInfo>,
    /// Engine-busy delta tracker. Mirrors the AMD reader's
    /// `vram_usage: Mutex<VramUsage>` pattern (including poisoning
    /// recovery via `refresh_with_lock`).
    engine_state: Mutex<EngineState>,
    /// Per-card Xe GT idle-residency delta tracker.
    gtidle_state: Mutex<GtidleState>,
    /// Per-card energy-counter delta tracker for the xe driver. The xe
    /// hwmon interface exposes cumulative energy (microjoules) rather
    /// than instantaneous power on some kernels; power is derived as
    /// ΔJ / Δs across samples.
    energy_state: Mutex<EnergyState>,
    /// Where the energy counter is persisted between one-shot runs (see
    /// [`energy_cache_path`]). Derived from the card's PCI address, which
    /// does not change, so the device symlink is canonicalized once.
    energy_cache_path: OnceLock<Option<PathBuf>>,
    /// The card's `device/hwmon/hwmon*` directories, kept across ticks so
    /// the four hwmon readers do not each list the directory every tick.
    /// Listed again when empty or when a held directory has gone (the
    /// `hwmonN` index changes after a driver rebind).
    hwmon_dirs: Mutex<Vec<PathBuf>>,
    /// Per-card Level Zero handle state (issue #248). Mirrors
    /// `engine_state` — delta-tracked behind a `Mutex` for power
    /// readings, only present when the Level Zero backend is compiled in,
    /// which is every Linux and Windows target.
    #[cfg(all_smi_level_zero)]
    level_zero_state: Mutex<crate::device::readers::intel_gpu_level_zero::LevelZeroState>,
}

impl IntelGpuCard {
    /// The card's hwmon directories for this tick.
    ///
    /// Reuses the list held from an earlier tick while every directory in it
    /// still exists, and lists `device/hwmon` otherwise: at most one listing
    /// per tick, and none in steady state. A card with no hwmon directory
    /// holds an empty list and pays one failed `read_dir` per tick.
    fn hwmon_dirs(&self, device_dir: &Path) -> Vec<PathBuf> {
        let mut held = self.hwmon_dirs.lock().unwrap_or_else(|e| e.into_inner());
        if held.is_empty() || !held.iter().all(|dir| dir.is_dir()) {
            *held = list_hwmon_dirs(device_dir);
        }
        held.clone()
    }
}

/// Render the discrete/integrated classification as the string we put in
/// `detail["Variant"]`.
fn variant_label(variant: MemoryVariant) -> &'static str {
    match variant {
        MemoryVariant::Discrete => "Discrete",
        MemoryVariant::Integrated => "Integrated",
    }
}

/// Per-card energy delta tracker for the xe driver. The xe hwmon
/// interface exposes cumulative energy counters (microjoules) instead
/// of instantaneous power: the first sample seeds, subsequent samples
/// compute average watts as ΔJ / Δs.
struct EnergyState {
    timestamp: Option<std::time::Instant>,
    energy_uj: u64,
    /// When the file cache was last persisted. Cache writes are
    /// throttled to [`ENERGY_CACHE_WRITE_INTERVAL`] so a 1 s sampling
    /// loop does not fsync the cache file on every tick.
    last_cache_write: Option<std::time::Instant>,
}

/// Compute average power (watts) from xe hwmon energy counters. The
/// first call in a process seeds the counter (returns 0.0); subsequent
/// calls return ΔJ / Δs from the monotonic clock. `cache_path`, when
/// present, points at a per-card state file (see [`energy_cache_path`])
/// that bridges across process invocations so `all-smi snapshot`
/// (one-shot) also sees power after its first run.
///
/// Callers must re-apply the power validation cap to the returned
/// value: the file-cache path trusts wall-clock timestamps, so clock
/// skew or a corrupted cache could otherwise produce an absurd delta.
/// Within this function the cache influence is already bounded by the
/// one-hour staleness window and saturating counter arithmetic.
///
/// `hwmon_dirs` is the card's hwmon directory list (see
/// [`IntelGpuCard::hwmon_dirs`]).
fn compute_power_from_energy(
    state: &Mutex<EnergyState>,
    hwmon_dirs: &[PathBuf],
    cache_path: Option<&Path>,
) -> f64 {
    let current_uj = read_energy_uj_in(hwmon_dirs);
    if current_uj == 0 {
        return 0.0;
    }

    let now_instant = std::time::Instant::now();
    let now_unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0);

    let mut guard = match state.lock() {
        Ok(g) => g,
        Err(_) => return 0.0,
    };

    let power = match guard.timestamp {
        // In-memory state available: monotonic-clock delta.
        Some(prev_ts) => {
            let delta_s = now_instant.duration_since(prev_ts).as_secs_f64();
            if delta_s > 0.0 {
                let delta_j = current_uj.saturating_sub(guard.energy_uj) as f64 / 1_000_000.0;
                delta_j / delta_s
            } else {
                0.0
            }
        }
        // First sample in this process: bridge via the file cache so a
        // one-shot `snapshot` invocation can still delta against the
        // previous run. Entries older than an hour seed instead of
        // deriving a meaningless average over the whole gap.
        None => match cache_path.and_then(read_energy_cache) {
            Some((cached_ts_ms, cached_uj)) => {
                let delta_s = now_unix_ms.saturating_sub(cached_ts_ms) as f64 / 1000.0;
                if delta_s > 0.0 && delta_s < 3600.0 {
                    let delta_j = current_uj.saturating_sub(cached_uj) as f64 / 1_000_000.0;
                    delta_j / delta_s
                } else {
                    0.0
                }
            }
            None => 0.0,
        },
    };

    let should_write_cache = match guard.last_cache_write {
        None => true,
        Some(last) => now_instant.duration_since(last) >= ENERGY_CACHE_WRITE_INTERVAL,
    };
    guard.timestamp = Some(now_instant);
    guard.energy_uj = current_uj;
    if should_write_cache && let Some(path) = cache_path {
        write_energy_cache(path, now_unix_ms, current_uj);
        guard.last_cache_write = Some(now_instant);
    }
    power
}

/// Derive a stable per-card cache path from the canonical PCI device
/// symlink target, rooted in the per-user cache directory (e.g.
/// `~/.cache/all-smi/energy-hwmon-0000:03:00.0`, resolved via
/// [`crate::common::paths::cache_dir`]). Returns `None` when no
/// home-like directory exists; the caller then runs with in-memory
/// state only, mirroring the energy WAL's downgrade behaviour.
///
/// The per-user location (instead of a fixed name in world-writable
/// `/tmp`) is deliberate: a predictable `/tmp` path would let any local
/// user pre-plant a symlink for a root-run all-smi to clobber, or
/// poison the cached counter to skew the reported power.
///
/// `cli`-gated because `common::paths` / `common::secure_write` sit
/// behind the `cli` feature (the optional `dirs` dependency); see the
/// `cfg(not(feature = "cli"))` stubs below for the library-only build.
#[cfg(feature = "cli")]
fn energy_cache_path(device_dir: &Path) -> Option<PathBuf> {
    let pci = std::fs::canonicalize(device_dir)
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
        .unwrap_or_else(|| "unknown".to_string());
    cache_dir().map(|d| d.join(format!("energy-hwmon-{pci}")))
}

/// Read `<unix_ms> <microjoules>` from the cache file. Refuses to read
/// through a symlink, or from a directory that [`ensure_trusted_dir`]
/// refuses, mirroring the energy WAL replay hardening in
/// [`crate::metrics::energy_wal`], so a planted link cannot redirect
/// the read. Any I/O or parse failure degrades to `None` (the caller
/// seeds instead).
#[cfg(feature = "cli")]
fn read_energy_cache(path: &Path) -> Option<(u64, u64)> {
    let path = ensure_trusted_dir(path.parent()?)
        .ok()?
        .join(path.file_name()?);
    let path = path.as_path();
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() {
        return None;
    }
    let content = std::fs::read_to_string(path).ok()?;
    let mut parts = content.split_whitespace();
    let ts_ms: u64 = parts.next()?.parse().ok()?;
    let uj: u64 = parts.next()?.parse().ok()?;
    Some((ts_ms, uj))
}

/// Persist `<unix_ms> <microjoules>` through the shared hardened writer
/// (`O_NOFOLLOW`, mode `0o600`, atomic rename; see
/// [`crate::common::secure_write`]) so the write can never follow a
/// symlink and concurrent snapshot invocations never observe a torn
/// file. Best-effort: a failure only costs the one-shot bridging, never
/// the in-memory delta.
#[cfg(feature = "cli")]
fn write_energy_cache(path: &Path, ts_ms: u64, uj: u64) {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return;
    };
    // This runs every minute, so a refusal is not logged.
    let Ok(dir) = create_trusted_dir(parent) else {
        return;
    };
    let _ = write_atomic_secure(&dir.join(name), format!("{ts_ms} {uj}").as_bytes());
}

// Library-only builds (`--no-default-features`) compile without
// `common::paths` / `common::secure_write`, both gated behind the
// `cli` feature for the optional `dirs` dependency. These stubs
// disable the file cache there: library consumers poll continuously
// and are fully served by the in-memory [`EnergyState`] delta; only
// the one-shot CLI `snapshot` flow needs cross-invocation bridging.
#[cfg(not(feature = "cli"))]
fn energy_cache_path(_device_dir: &Path) -> Option<PathBuf> {
    None
}

#[cfg(not(feature = "cli"))]
fn read_energy_cache(_path: &Path) -> Option<(u64, u64)> {
    None
}

#[cfg(not(feature = "cli"))]
fn write_energy_cache(_path: &Path, _ts_ms: u64, _uj: u64) {}

/// The reader itself. Holds a snapshot of cards discovered at
/// construction time. Hot-plug is not supported in v1 — matching the AMD
/// reader pattern, which also samples device list at `new()`.
pub struct IntelGpuReader {
    cards: Vec<IntelGpuCard>,
    /// Map of `/dev/dri/<basename>` to the index of the owning Intel
    /// card. Cached at construction time because the DRM minor layout
    /// is static across the lifetime of the kernel. See
    /// [`build_intel_drm_basenames`] for derivation details.
    intel_drm_basenames: HashMap<String, usize>,
    /// Root used for the per-process fdinfo walk. Production is
    /// `/proc`; tests inject a synthetic procfs tree under tempdir.
    proc_root: PathBuf,
    /// This tick's `/proc` fd walk. The xe VRAM fallback in `get_gpu_info`
    /// and the process rows read the same walk, so whichever runs second
    /// within the window reuses the first one's records.
    drm_fd_scan: CoalescedSlot<Vec<DrmFdRecord>>,
    /// The processes found by the last full walk. The walks in between look
    /// at no others.
    drm_pids: Mutex<DrmPidCache>,
}

impl Default for IntelGpuReader {
    fn default() -> Self {
        Self::new()
    }
}

impl IntelGpuReader {
    pub fn new() -> Self {
        Self::new_with_roots(Path::new("/sys/class/drm"), Path::new("/proc"))
    }

    /// Constructor used by tests: walk an arbitrary `cardN` root rather
    /// than the real `/sys/class/drm`. Production code uses
    /// [`IntelGpuReader::new`].
    #[cfg(test)]
    fn new_from_root(drm_root: &Path) -> Self {
        Self::new_with_roots(drm_root, Path::new("/proc"))
    }

    /// Internal constructor accepting arbitrary DRM and proc roots; production code uses default paths via [`IntelGpuReader::new`].
    fn new_with_roots(drm_root: &Path, proc_root: &Path) -> Self {
        let cards = discover_cards(drm_root);
        let card_refs: Vec<(PathBuf, usize)> = cards
            .iter()
            .enumerate()
            .map(|(i, c)| (c.card_path.clone(), i))
            .collect();
        let intel_drm_basenames = build_intel_drm_basenames(&card_refs, drm_root);
        Self {
            cards,
            intel_drm_basenames,
            proc_root: proc_root.to_path_buf(),
            drm_fd_scan: CoalescedSlot::new(),
            drm_pids: Mutex::new(DrmPidCache::default()),
        }
    }

    /// The Intel DRM fds of every process, from one `/proc` walk shared by
    /// the callers of one tick. Most walks visit only the processes that held
    /// one before, so a process that is new to the GPU is seen after up to
    /// `DRM_PID_RESCAN_INTERVAL`.
    fn drm_fd_records(&self) -> Arc<Vec<DrmFdRecord>> {
        let now = self.drm_fd_scan.now();
        self.drm_fd_scan
            .get_or_fetch(COALESCE_WINDOW, || {
                // A poisoned lock is safe to use: the cache is replaced only
                // after a walk has finished.
                let mut pids = self.drm_pids.lock().unwrap_or_else(|e| e.into_inner());
                Some(scan_intel_drm_fds_cached(
                    &self.intel_drm_basenames,
                    &self.proc_root,
                    &mut pids,
                    now,
                ))
            })
            .unwrap_or_default()
    }

    /// Compute the per-card static identity once and cache it.
    fn ensure_static_info<'a>(&self, card: &'a IntelGpuCard) -> &'a DeviceStaticInfo {
        card.static_info.get_or_init(|| {
            let device_dir = card.card_path.join("device");
            let name = resolve_device_name(&device_dir, card.device_id);

            let mut detail = HashMap::new();
            detail.insert("Device ID".to_string(), format!("{:#06x}", card.device_id));
            detail.insert(
                "Variant".to_string(),
                variant_label(card.variant).to_string(),
            );
            if !card.driver.is_empty() {
                detail.insert("Driver".to_string(), card.driver.clone());
            }
            if let Some(bus) = read_pci_bus_id(&device_dir) {
                detail.insert("PCI Bus".to_string(), bus);
            }
            // Architecture / SYCL classification — derived from the
            // marketing name so downstream consumers (Backend.AI's
            // accelerator-selection layer, the llama.cpp SYCL backend
            // picker, etc.) can rely on all-smi as a single source of
            // truth instead of reimplementing the same name-pattern
            // table. The classifier is intentionally pure-string so it
            // stays platform-agnostic and shareable with the Windows
            // reader.
            let arch = classify_intel_architecture(&name);
            detail.insert("Architecture".to_string(), arch.label().to_string());
            detail.insert(
                "SYCL Capable".to_string(),
                arch.sycl_capable_label().to_string(),
            );
            // The `"Utilization"` detail entry is populated dynamically
            // by `get_gpu_info` via the engine-busy refresh path.
            if card.variant == MemoryVariant::Integrated {
                detail.insert(
                    "Memory".to_string(),
                    "Shared system memory (no dedicated VRAM)".to_string(),
                );
            }
            // Baseline `Metrics Source`; L0 augmentation may upgrade it.
            detail.insert(
                "Metrics Source".to_string(),
                "sysfs (engine counters)".to_string(),
            );

            DeviceStaticInfo::with_details(name, None, detail)
        })
    }
}

impl GpuReader for IntelGpuReader {
    fn get_gpu_info(&self) -> Vec<GpuInfo> {
        let hostname = get_hostname();
        let time = jiff::ZonedDateTime::now()
            .strftime("%Y-%m-%d %H:%M:%S")
            .to_string();
        let mut out = Vec::with_capacity(self.cards.len());

        // Per-refresh lazy cache for the fdinfo VRAM fallback: one
        // `/proc` walk serves every xe card that needs it this cycle,
        // instead of each card re-walking `/proc` on its own.
        let mut fdinfo_vram_by_card: Option<HashMap<usize, u64>> = None;

        for (card_index, card) in self.cards.iter().enumerate() {
            let static_info = self.ensure_static_info(card);
            let mut detail = static_info.detail.clone();

            let device_dir = card.card_path.join("device");
            let (mut used_memory, total_memory) = read_memory_bytes(&device_dir, card.variant);
            // Whether the total came from the BAR2 heuristic rather
            // than a real sysfs VRAM counter; drives the `Source:
            // Memory` provenance label below. Only xe cards can be
            // classified Discrete without `tile0/vram0/total_bytes`.
            let total_from_bar2 = card.driver == "xe"
                && total_memory > 0
                && !has_nonzero_u64(&device_dir.join("tile0").join("vram0").join("total_bytes"));
            let frequency = read_frequency_mhz(&device_dir);
            // One listing of the hwmon directory serves all four readers.
            let hwmon_dirs = card.hwmon_dirs(&device_dir);
            let temperature = read_temperature_celsius_in(&hwmon_dirs);
            let mut power_consumption = read_power_watts_in(&hwmon_dirs);
            let fan_rpm = read_fan_rpm_in(&hwmon_dirs);

            // Round-trip values through the validation caps so that a
            // garbled sysfs file can never propagate u32::MAX into the
            // exporter. See the AMD reader for the same defence-in-depth
            // pattern.
            let temperature = temperature.min(MAX_GPU_TEMP_CELSIUS);
            let frequency = frequency.min(MAX_GPU_FREQ_MHZ);
            power_consumption = power_consumption.clamp(0.0, MAX_GPU_POWER_WATTS);
            let total_memory = total_memory.min(MAX_GPU_MEMORY_BYTES);
            used_memory = used_memory.min(total_memory);
            // Same defence for the fan tachometer: `read_fan_rpm` only
            // rejects a missing/unparseable file, not an implausibly large
            // one, so a garbled `fan1_input` could otherwise reach the
            // typed field and the exporter unclamped.
            let fan_rpm = fan_rpm.map(|rpm| rpm.min(MAX_GPU_FAN_RPM));

            sources::decorate_static_sources(
                &mut detail,
                total_memory,
                temperature,
                power_consumption,
                frequency,
                fan_rpm,
            );

            // `decorate_static_sources` labels any non-zero total as
            // "DRM sysfs"; correct the provenance when the total is in
            // fact the BAR2 size heuristic.
            if total_from_bar2 {
                detail.insert(
                    "Source: Memory".to_string(),
                    "PCI BAR2 size (xe)".to_string(),
                );
            }

            // xe driver: derive power from the hwmon energy counter when
            // instantaneous power (`power1_average`) is not exposed. The
            // derived value goes back through the MAX_GPU_POWER_WATTS
            // cap because the file-cache bridge trusts wall-clock
            // timestamps (see `compute_power_from_energy`).
            if power_consumption == 0.0 && card.driver == "xe" {
                let cache_path = card
                    .energy_cache_path
                    .get_or_init(|| energy_cache_path(&device_dir));
                let derived = compute_power_from_energy(
                    &card.energy_state,
                    &hwmon_dirs,
                    cache_path.as_deref(),
                )
                .clamp(0.0, MAX_GPU_POWER_WATTS);
                if derived > 0.0 {
                    power_consumption = derived;
                    detail.insert("Source: Power".to_string(), "energy delta (xe)".to_string());
                }
            }

            // xe driver: fall back to fdinfo for VRAM usage when
            // card-level sysfs counters are unavailable. The per-card
            // sums come from one shared `/proc` walk (see above).
            if used_memory == 0 && total_memory > 0 && card.driver == "xe" {
                let vram_by_card = fdinfo_vram_by_card
                    .get_or_insert_with(|| fold_vram_by_card(&self.drm_fd_records()));
                if let Some(&fdinfo_vram) = vram_by_card.get(&card_index)
                    && fdinfo_vram > 0
                {
                    used_memory = fdinfo_vram.min(total_memory);
                    detail.insert(
                        "Source: Memory".to_string(),
                        if total_from_bar2 {
                            "fdinfo used, PCI BAR2 total (xe)".to_string()
                        } else {
                            "fdinfo (xe)".to_string()
                        },
                    );
                }
            }

            // Engine-busy refresh — guarded by a per-card mutex.
            let readout = refresh_with_lock(&card.engine_state, &device_dir);
            let mut utilization = readout.primary_utilization.clamp(0.0, MAX_GPU_UTILIZATION);
            apply_engine_readout(&mut detail, &readout);
            sources::decorate_utilization_source(&mut detail, &readout);
            apply_gtidle_fallback(
                &card.driver,
                &readout,
                &card.gtidle_state,
                &device_dir,
                &mut detail,
                &mut utilization,
            );

            let uuid = build_uuid(card, &device_dir);

            out.push(GpuInfo {
                uuid,
                time: time.clone(),
                name: static_info.name.clone(),
                device_type: "GPU".to_string(),
                host_id: hostname.clone(),
                hostname: hostname.clone(),
                instance: hostname.clone(),
                utilization,
                ane_utilization: 0.0,
                dla_utilization: None,
                tensorcore_utilization: None,
                temperature,
                used_memory,
                total_memory,
                frequency,
                power_consumption,
                gpu_core_count: None,
                // Intel client GPUs do not expose NVML-style thermal
                // thresholds or P-states; leave those `None` so the UI
                // renders them as unavailable rather than as zero.
                temperature_threshold_slowdown: None,
                temperature_threshold_shutdown: None,
                temperature_threshold_max_operating: None,
                temperature_threshold_acoustic: None,
                performance_state: None,
                // Same hwmon tachometer value that `decorate_static_sources`
                // wrote into the `Fan Speed` detail string above. The typed
                // field feeds the TUI and the exporter; the detail entry
                // stays for snapshots and for the cross-reader overwrite
                // guard in `intel_gpu_level_zero::apply_fan`.
                fan_speed_rpm: fan_rpm,
                // NVIDIA-only hardware details.
                numa_node_id: None,
                gsp_firmware_mode: None,
                gsp_firmware_version: None,
                nvlink_remote_devices: Vec::new(),
                gpm_metrics: None,
                detail,
            });

            // Level Zero augmentation runs *after* the baseline
            // `GpuInfo` is pushed. On hosts without the L0 runtime, or
            // for cards L0 cannot bind to, this is a noop and the
            // sysfs baseline remains unchanged.
            #[cfg(all_smi_level_zero)]
            level_zero_glue::augment(card, &mut out, &device_dir);
        }

        out
    }

    fn get_process_info(&self) -> Vec<ProcessInfo> {
        intel_process_infos_from_usages(
            fold_process_usage(&self.drm_fd_records()),
            &self.card_uuids(),
        )
    }

    /// The fdinfo rows alone, without a sysinfo refresh (issue #504). The
    /// TUI collector merges them into its own process pass, which supplies
    /// name, user, CPU and RSS, so the default implementation's full
    /// `get_process_info` would only repeat that pass every tick.
    fn get_gpu_processes(&self) -> (Vec<ProcessInfo>, std::collections::HashSet<u32>) {
        let rows = intel_gpu_rows_from_usages(
            fold_process_usage(&self.drm_fd_records()),
            &self.card_uuids(),
        );
        let pids = rows.iter().map(|row| row.pid).collect();
        (rows, pids)
    }
}

impl IntelGpuReader {
    /// The {card_index -> uuid} map, built fresh each call so the UUID seen
    /// by per-process consumers matches whatever `get_gpu_info()` would emit
    /// at the same instant. The PCI bus is stable across the kernel's
    /// lifetime, but recomputing is microsecond-cheap and keeps the contract
    /// explicit.
    fn card_uuids(&self) -> HashMap<usize, String> {
        let mut card_uuids = HashMap::with_capacity(self.cards.len());
        for (idx, card) in self.cards.iter().enumerate() {
            card_uuids.insert(idx, build_uuid(card, &card.card_path.join("device")));
        }
        card_uuids
    }
}

// ---------- Discovery ----------

fn discover_cards(drm_root: &Path) -> Vec<IntelGpuCard> {
    let entries = match std::fs::read_dir(drm_root) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };

    let mut cards = Vec::new();
    for entry in entries.flatten() {
        if cards.len() >= MAX_DEVICES {
            break;
        }
        let path = entry.path();
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n.to_string(),
            None => continue,
        };

        // Match `cardN` exactly (not `card0-eDP-1` connector nodes).
        if !is_card_node(&name) {
            continue;
        }

        let device_dir = path.join("device");
        if !is_intel_vendor(&device_dir) {
            continue;
        }

        // Resolve the driver to confirm this is `i915` or `xe`. A bare
        // Intel vendor ID without a graphics driver attached (e.g. a
        // future Intel-vendor accelerator) MUST NOT be claimed by this
        // reader; that's what the Habana-vendor `0x1da3` separation in
        // `has_gaudi()` exists to prevent for the inverse case.
        let driver = resolve_driver(&device_dir);
        if driver != "i915" && driver != "xe" {
            continue;
        }

        let device_id = read_device_id(&device_dir).unwrap_or(0);
        let variant = classify_variant(&device_dir, &driver);

        let index = parse_card_index(&name);

        cards.push(IntelGpuCard {
            index,
            card_path: path,
            driver,
            device_id,
            variant,
            static_info: OnceLock::new(),
            engine_state: Mutex::new(EngineState::empty()),
            gtidle_state: Mutex::new(GtidleState::empty()),
            energy_state: Mutex::new(EnergyState {
                timestamp: None,
                energy_uj: 0,
                last_cache_write: None,
            }),
            energy_cache_path: OnceLock::new(),
            hwmon_dirs: Mutex::new(Vec::new()),
            #[cfg(all_smi_level_zero)]
            level_zero_state: Mutex::new(
                crate::device::readers::intel_gpu_level_zero::LevelZeroState::empty(),
            ),
        });
    }

    // Stable ordering by card index so UUID assignment and the reader
    // output stay deterministic across runs on the same machine.
    cards.sort_by_key(|c| c.index);
    cards
}

fn is_card_node(name: &str) -> bool {
    if let Some(rest) = name.strip_prefix("card") {
        !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())
    } else {
        false
    }
}

fn parse_card_index(name: &str) -> u32 {
    name.strip_prefix("card")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0)
}

fn is_intel_vendor(device_dir: &Path) -> bool {
    match std::fs::read_to_string(device_dir.join("vendor")) {
        Ok(s) => s.trim().eq_ignore_ascii_case("0x8086"),
        Err(_) => false,
    }
}

fn resolve_driver(device_dir: &Path) -> String {
    // `/sys/class/drm/cardN/device/driver` is a symlink to
    // `/sys/bus/pci/drivers/<driver>`; the file name is the driver name.
    match std::fs::read_link(device_dir.join("driver")) {
        Ok(target) => target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string(),
        Err(_) => String::new(),
    }
}

fn read_device_id(device_dir: &Path) -> Option<u32> {
    let s = std::fs::read_to_string(device_dir.join("device")).ok()?;
    parse_hex_u32(s.trim())
}

fn parse_hex_u32(s: &str) -> Option<u32> {
    let stripped = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);
    u32::from_str_radix(stripped, 16).ok()
}

fn read_pci_bus_id(device_dir: &Path) -> Option<String> {
    // The PCI bus id is the last path segment of the `device` symlink
    // target, e.g. `…/0000:03:00.0`. Falls back to None when the link is
    // missing (synthetic fixtures don't bother to create it).
    let link = std::fs::read_link(device_dir).ok()?;
    link.file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.to_string())
}

fn build_uuid(card: &IntelGpuCard, device_dir: &Path) -> String {
    // Prefer the PCI bus id when present, fall back to card index. The
    // resulting UUID is stable across the lifetime of the kernel.
    if let Some(bus) = read_pci_bus_id(device_dir) {
        format!("Intel-GPU-{bus}")
    } else {
        format!("Intel-GPU-card{}", card.index)
    }
}

fn classify_variant(device_dir: &Path, driver: &str) -> MemoryVariant {
    // The BAR2-size probe is limited to the xe driver: xe is where the
    // sysfs VRAM counters can be missing (Battlemage on kernels before
    // 6.14). i915 discrete parts always publish `mem_info_vram_total`,
    // and i915-era integrated parts may expose GMADR apertures larger
    // than the 256 MiB cutoff in `read_resource2_total_bytes`, which
    // would misclassify a laptop iGPU as a discrete card with a
    // fabricated VRAM total.
    if has_nonzero_u64(&device_dir.join("mem_info_vram_total"))
        || has_nonzero_u64(&device_dir.join("tile0").join("vram0").join("total_bytes"))
        || (driver == "xe" && read_resource2_total_bytes(device_dir) > 0)
    {
        MemoryVariant::Discrete
    } else {
        MemoryVariant::Integrated
    }
}

// ---------- Static identity ----------

fn resolve_device_name(device_dir: &Path, device_id: u32) -> String {
    // `device/label` exists on a handful of integrated SKUs that carry a
    // pre-cooked marketing string; it's rare but free to check.
    if let Ok(label) = std::fs::read_to_string(device_dir.join("label")) {
        let trimmed = label.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    resolve_intel_gpu_name(device_id)
}

// ---------- Detection helper ----------

#[path = "intel_gpu_linux/detection.rs"]
mod detection;

/// Check whether at least one Intel client GPU is present on this Linux
/// host. Walks `/sys/class/drm/card*` first (cheap), then falls back to
/// `lspci -n` so containers without `/sys` access still work.
///
/// Distinguishes Intel **GPUs** from Habana / Gaudi (vendor `0x1da3`,
/// not Intel) and from Intel network/storage devices by requiring the
/// PCI driver to be `i915` or `xe`. Defends against false positives on
/// hosts that have an Intel-vendor PCI device which is not a GPU at all.
pub fn has_intel_client_gpu() -> bool {
    detection::has_intel_client_gpu_from_root(Path::new("/sys/class/drm"))
}

#[cfg(all_smi_level_zero)]
#[path = "intel_gpu_linux/level_zero_glue.rs"]
mod level_zero_glue;

#[path = "intel_gpu_linux/sources.rs"]
mod sources;

#[cfg(test)]
#[path = "intel_gpu_linux/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "intel_gpu_linux/caching_tests.rs"]
mod caching_tests;
