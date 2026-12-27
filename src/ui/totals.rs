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

//! Integer totals over device values.

/// Sum device values, stopping at `u64::MAX` instead of overflowing.
///
/// The values can come from a remote host or a recording, so no range can be
/// assumed for them. `Iterator::sum` panics on overflow in debug builds and
/// wraps to a wrong total in release builds.
pub fn saturating_sum<T: Into<u64>>(values: impl IntoIterator<Item = T>) -> u64 {
    values
        .into_iter()
        .fold(0, |total: u64, value| total.saturating_add(value.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sums_and_saturates() {
        assert_eq!(saturating_sum(Vec::<u64>::new()), 0);
        assert_eq!(saturating_sum([1u64, 2, 3]), 6);
        assert_eq!(saturating_sum([u64::MAX, 1]), u64::MAX);
        // Narrower values are widened first, so their total is exact.
        assert_eq!(
            saturating_sum([u32::MAX, u32::MAX]),
            2 * u64::from(u32::MAX)
        );
    }
}
