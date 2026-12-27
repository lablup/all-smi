//! Unit conversion utilities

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

/// Convert kilohertz to megahertz
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[inline]
pub fn khz_to_mhz(khz: u32) -> u32 {
    khz / 1000
}

/// Convert hertz to megahertz
#[inline]
pub fn hz_to_mhz(hz: u64) -> u32 {
    (hz / 1_000_000) as u32
}

/// Convert millicelsius to celsius
#[inline]
pub fn millicelsius_to_celsius(millicelsius: u32) -> u32 {
    millicelsius / 1000
}

/// Order two readings by value, for sorting.
///
/// NaN, which stands for no reading, is below every number. Readers use a
/// negative value for the same purpose, so both kinds of missing reading end
/// up at the low end. Unlike `partial_cmp` with a fallback to `Equal`, this
/// is a total order, which `sort_by` requires.
pub fn compare_readings(a: f64, b: f64) -> std::cmp::Ordering {
    // Adding zero turns -0.0 into 0.0, which `total_cmp` tells apart.
    let key = |value: f64| {
        if value.is_nan() {
            f64::NEG_INFINITY
        } else {
            value + 0.0
        }
    };
    key(a).total_cmp(&key(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readings_sort_by_value_with_missing_ones_lowest() {
        let mut values = [5.0, f64::NAN, 100.0, -1.0, 0.0, -f64::NAN, 12.5];
        values.sort_by(|a, b| compare_readings(*b, *a));
        assert_eq!(values[..5], [100.0, 12.5, 5.0, 0.0, -1.0]);
        assert!(values[5].is_nan() && values[6].is_nan());
        assert_eq!(compare_readings(-0.0, 0.0), std::cmp::Ordering::Equal);
    }

    #[test]
    fn test_khz_to_mhz() {
        assert_eq!(khz_to_mhz(1000), 1);
        assert_eq!(khz_to_mhz(2500), 2);
        assert_eq!(khz_to_mhz(3600), 3);
        assert_eq!(khz_to_mhz(0), 0);
    }

    #[test]
    fn test_hz_to_mhz() {
        assert_eq!(hz_to_mhz(1_000_000), 1);
        assert_eq!(hz_to_mhz(2_500_000), 2);
        assert_eq!(hz_to_mhz(3_600_000_000), 3600);
        assert_eq!(hz_to_mhz(0), 0);
    }

    #[test]
    fn test_millicelsius_to_celsius() {
        assert_eq!(millicelsius_to_celsius(1000), 1);
        assert_eq!(millicelsius_to_celsius(25000), 25);
        assert_eq!(millicelsius_to_celsius(100500), 100);
        assert_eq!(millicelsius_to_celsius(0), 0);
    }
}
