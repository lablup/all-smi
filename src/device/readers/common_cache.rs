// SPDX-FileCopyrightText: © 2025 Inureyes <inureyes@gmail.com>
// SPDX-License-Identifier: MIT

//! Common caching utilities and structures for AI accelerator readers.
//!
//! This module provides unified caching patterns and structures to ensure consistency
//! across all accelerator reader implementations (NVIDIA, AMD, Apple Silicon, Tenstorrent,
//! Rebellions, Furiosa, NVIDIA Jetson).
//!
//! # Design Principles
//!
//! - Use `OnceLock` for thread-safe, one-time initialization
//! - Standardize on `HashMap` for device collections
//! - Provide extensible `detail` field for platform-specific information
//! - Maintain ~95% reduction in redundant API calls (from PR #69)

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Maximum number of devices supported per platform
pub const MAX_DEVICES: usize = 256;

/// How long one reader result is shared between the entry points of a
/// single collection tick.
///
/// Every reader is called once per tick for device rows and once for process
/// rows, and several of them answer both from the same vendor CLI output.
/// 500 ms is below the fastest poll interval (1 s), so a cached result never
/// leaks into the next tick, and above the time it takes to walk a handful of
/// readers. Matches `SNAPSHOT_COALESCE_WINDOW` in `windows_gpu_perf`.
pub const COALESCE_WINDOW: Duration = Duration::from_millis(500);

/// A result shared by the callers that ask for it within one window.
///
/// The first caller runs `fetch`; callers arriving while the stored value is
/// younger than the window get the same `Arc` without running it. A failed
/// fetch (`None`) is never stored, so the next caller tries again. The age is
/// measured from when the value was produced, not from when the fetch began.
///
/// The lock is held across `fetch`, so concurrent callers wait for the one
/// in flight instead of each starting their own. A caller that waited for a
/// fetch which then failed returns `None` instead of running `fetch` again:
/// otherwise a CLI that keeps timing out would make each concurrent caller
/// wait for one timeout per caller ahead of it.
#[derive(Debug)]
pub struct CoalescedSlot<T> {
    slot: Mutex<Option<(Instant, Arc<T>)>>,
    /// Fetches that have returned, successful or not. Read before taking the
    /// lock, so a caller can tell whether one finished while it waited.
    fetches_done: AtomicU64,
    /// A clock a test has frozen; [`Self::get_or_fetch`] reads it instead
    /// of `Instant::now` so reader-level tests cross the window without
    /// depending on how fast they run.
    #[cfg(test)]
    test_now: Mutex<Option<Instant>>,
}

impl<T> Default for CoalescedSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> CoalescedSlot<T> {
    pub const fn new() -> Self {
        Self {
            slot: Mutex::new(None),
            fetches_done: AtomicU64::new(0),
            #[cfg(test)]
            test_now: Mutex::new(None),
        }
    }

    /// Return the stored value when it is younger than `window`, otherwise
    /// run `fetch` and store what it returns.
    pub fn get_or_fetch(
        &self,
        window: Duration,
        fetch: impl FnOnce() -> Option<T>,
    ) -> Option<Arc<T>> {
        #[cfg(test)]
        if let Some(now) = *self.test_now.lock().unwrap_or_else(|e| e.into_inner()) {
            return self.get_or_fetch_at(now, window, fetch);
        }
        self.get_or_fetch_with(window, Instant::now, fetch)
    }

    /// The time [`Self::get_or_fetch`] goes by, for a `fetch` that keeps
    /// other timed state. Read it before that call, not inside `fetch`.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(now) = *self.test_now.lock().unwrap_or_else(|e| e.into_inner()) {
            return now;
        }
        Instant::now()
    }

    /// Freeze the clock [`Self::get_or_fetch`] sees at `now`, so a test that
    /// drives a reader through its public entry points controls whether two
    /// calls land inside one window.
    #[cfg(test)]
    pub(crate) fn set_test_now(&self, now: Instant) {
        *self.test_now.lock().unwrap_or_else(|e| e.into_inner()) = Some(now);
    }

    /// [`Self::get_or_fetch`] with the clock supplied by the caller, so tests
    /// cross the window without sleeping. `now` is the time of this call and
    /// also stamps a value fetched by it.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn get_or_fetch_at(
        &self,
        now: Instant,
        window: Duration,
        fetch: impl FnOnce() -> Option<T>,
    ) -> Option<Arc<T>> {
        self.get_or_fetch_with(window, || now, fetch)
    }

    fn get_or_fetch_with(
        &self,
        window: Duration,
        clock: impl Fn() -> Instant,
        fetch: impl FnOnce() -> Option<T>,
    ) -> Option<Arc<T>> {
        let seen = self.fetches_done.load(Ordering::Acquire);
        self.get_or_fetch_after(seen, window, clock, fetch)
    }

    /// [`Self::get_or_fetch_with`] for a caller that observed `seen`
    /// completed fetches before it started waiting for the lock.
    fn get_or_fetch_after(
        &self,
        seen: u64,
        window: Duration,
        clock: impl Fn() -> Instant,
        fetch: impl FnOnce() -> Option<T>,
    ) -> Option<Arc<T>> {
        // A poisoned lock only means an earlier fetch panicked; the stored
        // value is still a complete earlier result or `None`.
        let mut guard = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((produced_at, value)) = guard.as_ref()
            && clock().saturating_duration_since(*produced_at) < window
        {
            return Some(Arc::clone(value));
        }
        // A fetch finished while this caller waited and left nothing fresh:
        // it failed. Share that failure rather than repeating the attempt.
        if self.fetches_done.load(Ordering::Acquire) != seen {
            return None;
        }
        // Drop the stale value before fetching so a failure cannot leave it
        // behind to be served again.
        *guard = None;
        let fetched = fetch();
        self.fetches_done.fetch_add(1, Ordering::Release);
        let value = Arc::new(fetched?);
        *guard = Some((clock(), Arc::clone(&value)));
        Some(value)
    }
}

/// First delay after a failed run of a per-tick vendor CLI. Shorter than the
/// 30 s of the `nvidia-smi` fallback: these tools are the only source for
/// their device, and one transient failure should not hide it for that long.
pub const CLI_INITIAL_BACKOFF: Duration = Duration::from_secs(5);
/// Ceiling [`CLI_INITIAL_BACKOFF`] doubles up to.
pub const CLI_MAX_BACKOFF: Duration = Duration::from_secs(300);

#[derive(Debug)]
pub struct RetryGate {
    state: Mutex<RetryState>,
    /// A clock a test has frozen; [`Self::run_cli`] reads it instead of
    /// `Instant::now`.
    #[cfg(test)]
    test_now: Mutex<Option<Instant>>,
}

#[derive(Debug, Clone, Copy)]
struct RetryState {
    retry_at: Option<Instant>,
    /// Delay the next [`RetryGate::fail_with_backoff`] will apply.
    next_backoff: Option<Duration>,
    /// Outcomes recorded so far, so [`RetryGate::run`] can tell whether
    /// another caller recorded one while it was running.
    outcomes: u64,
}

impl RetryState {
    fn back_off(&mut self, now: Instant, initial: Duration, max: Duration) {
        let delay = self.next_backoff.unwrap_or(initial).min(max);
        self.retry_at = now.checked_add(delay);
        self.next_backoff = Some(delay.saturating_mul(2).min(max));
        self.outcomes = self.outcomes.wrapping_add(1);
    }
}

impl Default for RetryGate {
    fn default() -> Self {
        Self::new()
    }
}

impl RetryGate {
    pub const fn new() -> Self {
        Self {
            state: Mutex::new(RetryState {
                retry_at: None,
                next_backoff: None,
                outcomes: 0,
            }),
            #[cfg(test)]
            test_now: Mutex::new(None),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RetryState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether the operation should be skipped at `now`.
    pub fn is_blocked(&self, now: Instant) -> bool {
        self.lock().retry_at.is_some_and(|deadline| now < deadline)
    }

    /// Record a failure: block until `now + interval`.
    pub fn fail(&self, now: Instant, interval: Duration) {
        self.lock().retry_at = now.checked_add(interval);
    }

    /// Record a failure with a delay that starts at `initial` and doubles on
    /// each consecutive failure up to `max`. [`Self::clear`] resets it.
    pub fn fail_with_backoff(&self, now: Instant, initial: Duration, max: Duration) {
        self.lock().back_off(now, initial, max);
    }

    /// Run `op` unless blocked at `now`. `None` starts or lengthens the
    /// back-off, counted from the end of `op`; `Some` clears it. An `op` whose work succeeded without
    /// finding anything must therefore return `Some` of an empty value.
    ///
    /// No lock is held while `op` runs, so callers that arrive together all
    /// run it. When they fail together the back-off is lengthened once, not
    /// once per caller.
    pub fn run<T>(
        &self,
        now: Instant,
        initial: Duration,
        max: Duration,
        op: impl FnOnce() -> Option<T>,
    ) -> Option<T> {
        let outcomes_before = {
            let state = self.lock();
            if state.retry_at.is_some_and(|deadline| now < deadline) {
                return None;
            }
            state.outcomes
        };
        let started = Instant::now();
        let value = op();
        if value.is_some() {
            self.clear();
        } else {
            // A tool that hangs has used up part of the delay by now. Whole
            // seconds are enough for that.
            let now = now + Duration::from_secs(started.elapsed().as_secs());
            let mut state = self.lock();
            if state.outcomes == outcomes_before {
                state.back_off(now, initial, max);
            }
        }
        value
    }

    /// [`Self::run`] with the schedule of the per-tick vendor CLIs.
    pub fn run_cli<T>(&self, op: impl FnOnce() -> Option<T>) -> Option<T> {
        #[cfg(not(test))]
        let now = Instant::now();
        #[cfg(test)]
        let now = self
            .test_now
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unwrap_or_else(Instant::now);
        self.run(now, CLI_INITIAL_BACKOFF, CLI_MAX_BACKOFF, op)
    }

    /// Freeze the clock [`Self::run_cli`] sees at `now`.
    #[cfg(test)]
    pub(crate) fn set_test_now(&self, now: Instant) {
        *self.test_now.lock().unwrap_or_else(|e| e.into_inner()) = Some(now);
    }

    /// Record a success: unblock and forget the accumulated back-off.
    pub fn clear(&self) {
        let mut state = self.lock();
        state.retry_at = None;
        state.next_backoff = None;
        state.outcomes = state.outcomes.wrapping_add(1);
    }
}

/// Common structure for static device information that doesn't change during runtime.
///
/// This structure is designed to be cached once per device and reused across all
/// subsequent metric collections. The `detail` field provides extensibility for
/// platform-specific information without breaking the common interface.
#[derive(Debug, Clone)]
pub struct DeviceStaticInfo {
    /// Device name (e.g., "NVIDIA RTX 4090", "Apple M2 Ultra", "Furiosa RNGD")
    pub name: String,

    /// Device UUID if available (not all devices have UUIDs)
    pub uuid: Option<String>,

    /// Extensible key-value storage for platform-specific details
    /// Examples:
    /// - NVIDIA: "CUDA Version" => "12.0", "PCIe Generation" => "4"
    /// - AMD: "ROCm Version" => "5.7", "VBIOS Version" => "xxx"
    /// - Apple: "Architecture" => "M2", "Die Count" => "2"
    pub detail: HashMap<String, String>,
}

impl DeviceStaticInfo {
    /// Creates a new DeviceStaticInfo with pre-populated details
    pub fn with_details(
        name: String,
        uuid: Option<String>,
        detail: HashMap<String, String>,
    ) -> Self {
        Self { name, uuid, detail }
    }
}

/// Helper for building detail HashMap with consistent patterns
#[derive(Debug, Default)]
pub struct DetailBuilder {
    detail: HashMap<String, String>,
}

impl DetailBuilder {
    /// Creates a new DetailBuilder
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts a key-value pair, returns self for chaining
    pub fn insert(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.detail.insert(key.into(), value.into());
        self
    }

    /// Inserts a key-value pair only if the value is Some
    pub fn insert_optional(
        mut self,
        key: impl Into<String>,
        value: Option<impl Into<String>>,
    ) -> Self {
        if let Some(v) = value {
            self.detail.insert(key.into(), v.into());
        }
        self
    }

    /// Inserts library/driver information
    pub fn insert_lib_info(self, name: &str, version: Option<&str>) -> Self {
        let key = format!("{name} Version");
        if let Some(ver) = version {
            self.insert(key, ver)
        } else {
            self
        }
    }

    /// Inserts PCI information in a consistent format
    pub fn insert_pci_info(
        self,
        bus_id: Option<&str>,
        link_gen: Option<&str>,
        link_width: Option<&str>,
    ) -> Self {
        self.insert_optional("PCI Bus ID", bus_id)
            .insert_optional("PCIe Generation", link_gen)
            .insert_optional("PCIe Link Width", link_width)
    }

    /// Builds the final HashMap
    pub fn build(self) -> HashMap<String, String> {
        self.detail
    }
}

/// Macro for building a detail HashMap with optional values
///
/// This macro simplifies the common pattern of building a HashMap where
/// some values might be None and should be skipped.
///
/// # Examples
///
/// ```ignore
/// let details = build_detail_map! {
///     "Name" => Some(device_name),
///     "UUID" => device_uuid,  // Option<String>
///     "Driver" => Some("nvidia-smi".to_string()),
///     "Temperature" => temp.map(|t| format!("{}°C", t)),
/// };
/// ```
#[macro_export]
macro_rules! build_detail_map {
    ($($key:expr_2021 => $value:expr_2021),* $(,)?) => {{
        let mut map = std::collections::HashMap::new();
        $(
            if let Some(val) = $value {
                map.insert($key.to_string(), val.to_string());
            }
        )*
        map
    }};
}

/// Macro for initializing a static device cache with consistent error handling
///
/// This macro provides a standard way to initialize OnceLock-based caches
/// across all accelerator readers.
///
/// # Examples
///
/// ```ignore
/// static DEVICE_CACHE: OnceLock<HashMap<u32, DeviceStaticInfo>> = OnceLock::new();
///
/// cache_device_static_info!(&DEVICE_CACHE, u32, || {
///     // Discovery function that returns Result<HashMap<u32, DeviceStaticInfo>>
///     discover_nvidia_devices()
/// });
/// ```
#[macro_export]
macro_rules! cache_device_static_info {
    ($cache:expr_2021, $key_type:ty, $discovery_fn:expr_2021) => {{
        if $cache.get().is_some() {
            return Ok(());
        }

        let devices = $discovery_fn?;

        // Validate device count
        let count = devices.len();
        let max = $crate::device::readers::common_cache::MAX_DEVICES;
        if count > max {
            return Err(format!("Too many devices detected: {count} (max: {max})").into());
        }

        let cache_map = devices.into_iter().collect::<std::collections::HashMap<
            $key_type,
            $crate::device::readers::common_cache::DeviceStaticInfo,
        >>();

        let _ = $cache.set(cache_map);
        Ok(())
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detail_builder() {
        let details = DetailBuilder::new()
            .insert("Key1", "Value1")
            .insert_optional("Key2", Some("Value2"))
            .insert_optional("Key3", None::<String>)
            .insert_lib_info("CUDA", Some("12.0"))
            .insert_pci_info(Some("00:03.0"), Some("4"), Some("x16"))
            .build();

        assert_eq!(details.get("Key1"), Some(&"Value1".to_string()));
        assert_eq!(details.get("Key2"), Some(&"Value2".to_string()));
        assert_eq!(details.get("Key3"), None);
        assert_eq!(details.get("CUDA Version"), Some(&"12.0".to_string()));
        assert_eq!(details.get("PCI Bus ID"), Some(&"00:03.0".to_string()));
        assert_eq!(details.get("PCIe Generation"), Some(&"4".to_string()));
        assert_eq!(details.get("PCIe Link Width"), Some(&"x16".to_string()));
    }

    #[test]
    fn coalesced_slot_reuses_a_value_inside_the_window() {
        let slot = CoalescedSlot::new();
        let calls = std::cell::Cell::new(0);
        let fetch = || {
            calls.set(calls.get() + 1);
            Some(calls.get())
        };
        let t0 = Instant::now();

        let first = slot.get_or_fetch_at(t0, COALESCE_WINDOW, fetch);
        let second = slot.get_or_fetch_at(t0 + Duration::from_millis(499), COALESCE_WINDOW, fetch);
        assert_eq!(first.as_deref(), Some(&1));
        assert_eq!(second.as_deref(), Some(&1));
        assert_eq!(calls.get(), 1);

        let third = slot.get_or_fetch_at(t0 + Duration::from_millis(500), COALESCE_WINDOW, fetch);
        assert_eq!(third.as_deref(), Some(&2));
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn coalesced_slot_does_not_cache_a_failure() {
        let slot: CoalescedSlot<u32> = CoalescedSlot::new();
        let t0 = Instant::now();

        assert!(slot.get_or_fetch_at(t0, COALESCE_WINDOW, || None).is_none());
        let value = slot.get_or_fetch_at(t0, COALESCE_WINDOW, || Some(7));
        assert_eq!(value.as_deref(), Some(&7));

        // A failure after the window also drops the stale value.
        let later = t0 + Duration::from_secs(1);
        assert!(
            slot.get_or_fetch_at(later, COALESCE_WINDOW, || None)
                .is_none()
        );
        let again = slot.get_or_fetch_at(later, COALESCE_WINDOW, || Some(9));
        assert_eq!(again.as_deref(), Some(&9));
    }

    #[test]
    fn coalesced_slot_waiter_shares_the_failure_of_the_fetch_it_waited_for() {
        let slot: CoalescedSlot<u32> = CoalescedSlot::new();
        let t0 = Instant::now();
        // The waiter reads the counter, then another caller's fetch runs
        // and fails before the waiter gets the lock.
        let seen = slot.fetches_done.load(Ordering::Acquire);
        assert!(slot.get_or_fetch_at(t0, COALESCE_WINDOW, || None).is_none());

        let ran = std::cell::Cell::new(false);
        let waited = slot.get_or_fetch_after(
            seen,
            COALESCE_WINDOW,
            || t0,
            || {
                ran.set(true);
                Some(1)
            },
        );
        assert!(waited.is_none());
        assert!(!ran.get(), "a waiter must not repeat a failed fetch");

        // A caller arriving after that failure tries again.
        assert_eq!(
            slot.get_or_fetch_at(t0, COALESCE_WINDOW, || Some(2))
                .as_deref(),
            Some(&2)
        );
    }

    #[test]
    fn coalesced_slot_waiter_gets_the_value_of_the_fetch_it_waited_for() {
        let slot: CoalescedSlot<u32> = CoalescedSlot::new();
        let t0 = Instant::now();
        let seen = slot.fetches_done.load(Ordering::Acquire);
        assert!(
            slot.get_or_fetch_at(t0, COALESCE_WINDOW, || Some(5))
                .is_some()
        );

        let waited = slot.get_or_fetch_after(seen, COALESCE_WINDOW, || t0, || Some(6));
        assert_eq!(waited.as_deref(), Some(&5));
    }

    #[test]
    fn retry_gate_blocks_until_the_deadline() {
        let gate = RetryGate::new();
        let t0 = Instant::now();
        assert!(!gate.is_blocked(t0));

        gate.fail(t0, Duration::from_secs(60));
        assert!(gate.is_blocked(t0));
        assert!(gate.is_blocked(t0 + Duration::from_secs(59)));
        assert!(!gate.is_blocked(t0 + Duration::from_secs(60)));

        gate.fail(t0, Duration::from_secs(60));
        gate.clear();
        assert!(!gate.is_blocked(t0));
    }

    #[test]
    fn retry_gate_backoff_doubles_to_the_cap_and_resets_on_clear() {
        let gate = RetryGate::new();
        let t0 = Instant::now();
        let initial = Duration::from_secs(30);
        let max = Duration::from_secs(300);

        // 30, 60, 120, 240, then capped at 300.
        for expected in [30, 60, 120, 240, 300, 300] {
            gate.fail_with_backoff(t0, initial, max);
            assert!(gate.is_blocked(t0 + Duration::from_secs(expected - 1)));
            assert!(!gate.is_blocked(t0 + Duration::from_secs(expected)));
        }

        gate.clear();
        gate.fail_with_backoff(t0, initial, max);
        assert!(!gate.is_blocked(t0 + Duration::from_secs(30)));
    }

    #[test]
    fn retry_gate_run_skips_the_operation_and_doubles_the_delay() {
        let gate = RetryGate::new();
        let calls = std::cell::Cell::new(0);
        let run = |now, answer: Option<u32>| {
            gate.run(now, CLI_INITIAL_BACKOFF, CLI_MAX_BACKOFF, || {
                calls.set(calls.get() + 1);
                answer
            })
        };
        let mut now = Instant::now();
        for (failures, delay) in [5, 10, 20, 40, 80, 160, 300, 300].into_iter().enumerate() {
            assert_eq!(run(now, None), None);
            assert_eq!(calls.get(), failures + 1);
            // Blocked until the deadline: the operation is not called.
            assert_eq!(run(now + Duration::from_secs(delay - 1), Some(1)), None);
            assert_eq!(calls.get(), failures + 1);
            now += Duration::from_secs(delay);
        }

        // A success resets the schedule, also when it found nothing.
        assert_eq!(run(now, Some(0)), Some(0));
        assert_eq!(run(now, None), None);
        assert!(!gate.is_blocked(now + CLI_INITIAL_BACKOFF));
    }

    #[test]
    fn retry_gate_counts_callers_that_fail_together_once() {
        let gate = RetryGate::new();
        let t0 = Instant::now();
        let fail =
            |op: &dyn Fn() -> Option<()>| gate.run(t0, CLI_INITIAL_BACKOFF, CLI_MAX_BACKOFF, op);
        // Three callers inside one another are three that overlap in time.
        fail(&|| fail(&|| fail(&|| None)));
        assert!(gate.is_blocked(t0));
        assert!(!gate.is_blocked(t0 + CLI_INITIAL_BACKOFF));

        // The next failure is the second one, not the fourth.
        let t1 = t0 + CLI_INITIAL_BACKOFF;
        gate.run(t1, CLI_INITIAL_BACKOFF, CLI_MAX_BACKOFF, || None::<()>);
        assert!(!gate.is_blocked(t1 + CLI_INITIAL_BACKOFF * 2));

        // A caller that fails while another succeeds does not hide the tool.
        let t2 = t1 + CLI_INITIAL_BACKOFF * 2;
        gate.run(t2, CLI_INITIAL_BACKOFF, CLI_MAX_BACKOFF, || {
            gate.run(t2, CLI_INITIAL_BACKOFF, CLI_MAX_BACKOFF, || Some(()));
            None::<()>
        });
        assert!(!gate.is_blocked(t2));
    }

    #[test]
    fn retry_gate_counts_the_delay_from_the_end_of_the_operation() {
        let gate = RetryGate::new();
        let t0 = Instant::now();
        gate.run(t0, CLI_INITIAL_BACKOFF, CLI_MAX_BACKOFF, || {
            std::thread::sleep(Duration::from_millis(1050));
            None::<()>
        });
        let deadline = t0 + Duration::from_secs(1) + CLI_INITIAL_BACKOFF;
        assert!(gate.is_blocked(deadline - Duration::from_millis(1)));
    }

    #[test]
    fn retry_gate_does_not_hold_its_lock_while_running() {
        let gate = RetryGate::new();
        gate.run_cli(|| {
            assert!(gate.state.try_lock().is_ok());
            Some(())
        });
    }

    #[test]
    fn test_build_detail_map_macro() {
        let name = Some("Device".to_string());
        let uuid: Option<String> = None;
        let temp = Some(75);

        let details = build_detail_map! {
            "Name" => name,
            "UUID" => uuid,
            "Temperature" => temp.map(|t| format!("{t}°C")),
        };

        assert_eq!(details.get("Name"), Some(&"Device".to_string()));
        assert_eq!(details.get("UUID"), None);
        assert_eq!(details.get("Temperature"), Some(&"75°C".to_string()));
    }

    type Cache = std::sync::OnceLock<HashMap<u32, DeviceStaticInfo>>;
    type MacroResult = Result<(), Box<dyn std::error::Error>>;

    fn info(i: u32) -> (u32, DeviceStaticInfo) {
        (
            i,
            DeviceStaticInfo {
                name: format!("dev{i}"),
                uuid: None,
                detail: HashMap::new(),
            },
        )
    }

    fn fill(cache: &Cache, count: u32) -> MacroResult {
        crate::cache_device_static_info!(
            cache,
            u32,
            Ok::<_, Box<dyn std::error::Error>>((0..count).map(info).collect::<Vec<_>>())
        )
    }

    #[test]
    fn cache_macro_fills_the_cache_once() {
        let cache = Cache::new();
        fill(&cache, 2).unwrap();
        assert_eq!(cache.get().map(HashMap::len), Some(2));
        // A second call returns early and keeps the first map.
        fill(&cache, 5).unwrap();
        assert_eq!(cache.get().map(HashMap::len), Some(2));
    }

    #[test]
    fn cache_macro_rejects_too_many_devices() {
        let cache = Cache::new();
        let err = fill(&cache, MAX_DEVICES as u32 + 1).unwrap_err();
        assert!(err.to_string().contains("Too many devices detected"));
        assert!(cache.get().is_none());
    }
}
