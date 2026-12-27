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

//! Thermal state monitoring for macOS
//!
//! This module provides access to the system thermal state using
//! NSProcessInfo.thermalState, which indicates the current thermal
//! pressure level on the system.
//!
//! ## Thermal States
//! - Nominal: Normal operating conditions
//! - Fair: Elevated thermal load
//! - Serious: High thermal load, system may throttle
//! - Critical: Maximum thermal load, heavy throttling
//!
//! ## References
//! - Apple Developer Documentation: NSProcessInfo.thermalState

use std::ffi::c_void;
use std::sync::OnceLock;

// Objective-C runtime linkage
#[link(name = "objc", kind = "dylib")]
unsafe extern "C" {
    fn objc_getClass(name: *const i8) -> *mut c_void;
    fn sel_registerName(name: *const i8) -> *mut c_void;
    /// Declared without a signature on purpose: the function has to be called
    /// through a pointer of the type of the method it dispatches to.
    fn objc_msgSend();
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

/// An autorelease pool for the current scope. The collection threads have
/// none, and what is autoreleased without one stays allocated until the thread
/// ends.
struct AutoreleasePool(*mut c_void);

impl AutoreleasePool {
    fn new() -> Self {
        // SAFETY: takes no argument and may be called on any thread.
        Self(unsafe { objc_autoreleasePoolPush() })
    }
}

impl Drop for AutoreleasePool {
    fn drop(&mut self) {
        // SAFETY: `self.0` came from the matching push. The type is not
        // `Send` (raw pointer), so this is the thread that pushed it, and
        // scoping keeps nested pools in order.
        unsafe { objc_autoreleasePoolPop(self.0) }
    }
}

/// `+[NSProcessInfo processInfo]` and `-[NSProcessInfo thermalState]`.
struct Messages {
    class: *mut c_void,
    process_info: *mut c_void,
    thermal_state: *mut c_void,
}

// SAFETY: a class and registered selectors are process-wide, immutable, and
// never freed.
unsafe impl Send for Messages {}
// SAFETY: as above.
unsafe impl Sync for Messages {}

impl Messages {
    /// `None` when the runtime does not know the class; not cached then.
    fn get() -> Option<&'static Self> {
        static MESSAGES: OnceLock<Messages> = OnceLock::new();
        if let Some(messages) = MESSAGES.get() {
            return Some(messages);
        }
        // SAFETY: the arguments are NUL-terminated string literals.
        let messages = unsafe {
            Self {
                class: objc_getClass(c"NSProcessInfo".as_ptr()),
                process_info: sel_registerName(c"processInfo".as_ptr()),
                thermal_state: sel_registerName(c"thermalState".as_ptr()),
            }
        };
        let complete = !messages.class.is_null()
            && !messages.process_info.is_null()
            && !messages.thermal_state.is_null();
        complete.then(|| MESSAGES.get_or_init(|| messages))
    }
}

/// Thermal state levels as defined by NSProcessInfo
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i64)]
pub enum ThermalState {
    /// The thermal state is within normal limits
    Nominal = 0,
    /// The thermal state is slightly elevated
    Fair = 1,
    /// The thermal state is high
    Serious = 2,
    /// The thermal state is significantly impacting performance
    Critical = 3,
}

impl ThermalState {
    /// Convert from raw integer value
    pub fn from_raw(value: i64) -> Self {
        match value {
            0 => ThermalState::Nominal,
            1 => ThermalState::Fair,
            2 => ThermalState::Serious,
            3 => ThermalState::Critical,
            _ => ThermalState::Nominal, // Default to nominal for unknown values
        }
    }

    /// Get the string representation for thermal state
    pub fn as_str(&self) -> &'static str {
        match self {
            ThermalState::Nominal => "Nominal",
            ThermalState::Fair => "Fair",
            ThermalState::Serious => "Serious",
            ThermalState::Critical => "Critical",
        }
    }

    /// Check if the system is under thermal pressure
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests call it.
    pub fn is_throttling(&self) -> bool {
        matches!(self, ThermalState::Serious | ThermalState::Critical)
    }
}

impl std::fmt::Display for ThermalState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// Get the current system thermal state
///
/// This uses the NSProcessInfo.thermalState property to get the current
/// thermal pressure level on the system.
///
/// # Returns
/// The current thermal state, or Nominal if the state cannot be determined.
pub fn get_thermal_state() -> ThermalState {
    type SendObject = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
    type SendInteger = unsafe extern "C" fn(*mut c_void, *mut c_void) -> isize;

    let Some(messages) = Messages::get() else {
        return ThermalState::Nominal;
    };
    let _pool = AutoreleasePool::new();
    let send = objc_msgSend as unsafe extern "C" fn();
    // SAFETY: `processInfo` takes no argument and returns an object, and
    // `thermalState` takes none and returns an `NSInteger`, so the pointer
    // types match the methods. The receivers are a live class and the
    // process-info object it returned, null-checked, used inside the pool.
    let state = unsafe {
        let send_object = std::mem::transmute::<unsafe extern "C" fn(), SendObject>(send);
        let send_integer = std::mem::transmute::<unsafe extern "C" fn(), SendInteger>(send);
        let process_info = send_object(messages.class, messages.process_info);
        if process_info.is_null() {
            return ThermalState::Nominal;
        }
        send_integer(process_info, messages.thermal_state)
    };
    ThermalState::from_raw(state as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_thermal_state_from_raw() {
        assert_eq!(ThermalState::from_raw(0), ThermalState::Nominal);
        assert_eq!(ThermalState::from_raw(1), ThermalState::Fair);
        assert_eq!(ThermalState::from_raw(2), ThermalState::Serious);
        assert_eq!(ThermalState::from_raw(3), ThermalState::Critical);
        assert_eq!(ThermalState::from_raw(99), ThermalState::Nominal); // Unknown
    }

    /// Collections run on threads without an autorelease pool of their own.
    #[test]
    fn repeated_reads_on_a_spawned_thread_return_a_known_state() {
        std::thread::spawn(|| {
            for _ in 0..10_000 {
                assert!(matches!(
                    get_thermal_state(),
                    ThermalState::Nominal
                        | ThermalState::Fair
                        | ThermalState::Serious
                        | ThermalState::Critical
                ));
            }
        })
        .join()
        .expect("every read returned");
    }

    #[test]
    fn test_thermal_state_strings() {
        assert_eq!(ThermalState::Nominal.as_str(), "Nominal");
        assert_eq!(ThermalState::Fair.as_str(), "Fair");
        assert_eq!(ThermalState::Serious.as_str(), "Serious");
        assert_eq!(ThermalState::Critical.as_str(), "Critical");
    }

    #[test]
    fn test_is_throttling() {
        assert!(!ThermalState::Nominal.is_throttling());
        assert!(!ThermalState::Fair.is_throttling());
        assert!(ThermalState::Serious.is_throttling());
        assert!(ThermalState::Critical.is_throttling());
    }

    #[test]
    fn test_display_trait() {
        assert_eq!(format!("{}", ThermalState::Nominal), "Nominal");
        assert_eq!(format!("{}", ThermalState::Critical), "Critical");
    }
}
