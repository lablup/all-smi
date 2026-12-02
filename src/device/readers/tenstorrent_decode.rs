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

//! Pure decoders for the Tenstorrent telemetry registers and the per-board
//! table, kept apart from the luwen-bound reader so they can be unit tested
//! without a `Chip`.

/// Decodes a Wormhole limit register (`tdp`, `tdc`): the firmware packs the
/// limit in bits 16..32 and the live reading in bits 0..16 (luwen's
/// `Telemetry::power()` and `current()` read the low half). Blackhole leaves
/// the upper half empty and reports the limit in its own telemetry tag
/// (`tdp_limit_max`, `tdc_limit_max`), which is the fallback here. `None`
/// when neither source carries a limit, so the caller writes no key.
pub(super) fn decode_limit(register: u32, limit_max: u32) -> Option<u32> {
    match register >> 16 {
        0 if limit_max == 0 => None,
        0 => Some(limit_max),
        limit => Some(limit),
    }
}

/// Decodes the `thm_limits` register as tt-smi does: on Wormhole the low
/// half is the thermal limit and the upper half the L1 thermal-trip
/// threshold (`get_wh_chip_limits`); Blackhole reports a plain value, which
/// the mask leaves unchanged. `None` for 0, so a card without the register
/// publishes no limit.
pub(super) fn decode_thermal_limit(register: u32) -> Option<u32> {
    match register & 0xFFFF {
        0 => None,
        limit => Some(limit),
    }
}

/// Formats the ARC firmware register as `MAJOR.MINOR.PATCH.BUILD`, one
/// byte each, most significant first. luwen's `arc_fw_version()` drops the
/// top byte, so `0x02190000` (which luwen itself names "arc fw 2.25.0.0")
/// came out as `25.0.0`. `None` for 0: Blackhole never fills the register.
pub(super) fn format_arc_fw_version(register: u32) -> Option<String> {
    if register == 0 {
        return None;
    }
    let [b3, b2, b1, b0] = register.to_be_bytes();
    Some(format!("{b3}.{b2}.{b1}.{b0}"))
}

const GIB: u64 = 1024 * 1024 * 1024;

/// Total memory and TDP for the board type luwen reports.
///
/// Wormhole values follow the card comparison table at
/// <https://docs.tenstorrent.com/aibs/wormhole/index.html>: n150 has one
/// ASIC with 12 GB GDDR6 and 160 W TBP, n300 two ASICs with 24 GB and 300 W.
/// Detection opens only local chips (`local_only: true`), so an n300 shows
/// up as its single local ASIC whose telemetry power covers that ASIC
/// alone. The figures are therefore per ASIC: 12 GiB on both boards and
/// half of the n300 TBP. `estimate_utilization` divides by the TDP.
pub(super) fn determine_memory_and_tdp(board_type: &str) -> (u64, f64) {
    match board_type {
        s if s.contains("e75") => (2 * GIB, 75.0),
        s if s.contains("e150") => (8 * GIB, 200.0),
        s if s.contains("e300") => (12 * GIB, 300.0),
        s if s.contains("galaxy") => (32 * GIB, 200.0),
        s if s.contains("n150") => (12 * GIB, 160.0),
        s if s.contains("n300") => (12 * GIB, 150.0),
        _ => (8 * GIB, 200.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_limit_reads_the_upper_half() {
        assert_eq!(decode_limit((160 << 16) | 145, 0), Some(160));
        assert_eq!(decode_limit((200 << 16) | 120, 0), Some(200));
        // The packed limit wins over the Blackhole tag when both exist.
        assert_eq!(decode_limit((160 << 16) | 145, 300), Some(160));
    }

    #[test]
    fn decode_limit_falls_back_to_the_limit_max_tag() {
        assert_eq!(decode_limit(145, 300), Some(300));
        assert_eq!(decode_limit(145, 0), None);
        assert_eq!(decode_limit(0, 0), None);
    }

    #[test]
    fn decode_thermal_limit_reads_the_low_half() {
        assert_eq!(decode_thermal_limit((75 << 16) | 90), Some(90));
        assert_eq!(decode_thermal_limit(90), Some(90));
        assert_eq!(decode_thermal_limit(75 << 16), None);
        assert_eq!(decode_thermal_limit(0), None);
    }

    #[test]
    fn arc_firmware_keeps_the_major_byte() {
        assert_eq!(
            format_arc_fw_version(0x0219_0000).as_deref(),
            Some("2.25.0.0")
        );
        assert_eq!(
            format_arc_fw_version(0x0102_0304).as_deref(),
            Some("1.2.3.4")
        );
        assert_eq!(format_arc_fw_version(0), None);
    }

    #[test]
    fn wormhole_boards_use_per_asic_values() {
        assert_eq!(determine_memory_and_tdp("n150"), (12 * GIB, 160.0));
        assert_eq!(determine_memory_and_tdp("n300"), (12 * GIB, 150.0));
        assert_eq!(determine_memory_and_tdp("unknown"), (8 * GIB, 200.0));
    }
}
