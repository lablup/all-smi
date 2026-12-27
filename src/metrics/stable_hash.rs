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

//! The key hash of the energy WAL (see [`super::energy_wal`]).
//!
//! The WAL identifies devices by hash and outlives the binary that wrote it,
//! so the hash must not depend on the Rust release, as the standard library's
//! default hasher may. This one is SipHash-1-3 with a zero key over the bytes
//! `str` feeds a hasher, which is what every all-smi release before it was
//! pinned has written.

/// SipHash-1-3 with key (0, 0) over one message: each part's UTF-8 bytes
/// followed by a single `0xFF` byte, in order. This is the WAL v1 key hash.
///
/// Changing its output orphans every persisted energy total.
pub(crate) fn wal_key_hash(parts: &[&str]) -> u64 {
    // The SipHash initialization constants, unchanged by the zero key.
    let mut v: [u64; 4] = [
        0x736f_6d65_7073_6575,
        0x646f_7261_6e64_6f6d,
        0x6c79_6765_6e65_7261,
        0x7465_6462_7974_6573,
    ];
    let mut word = 0u64;
    let mut len = 0usize;
    for byte in parts.iter().flat_map(|part| part.bytes().chain([0xFF])) {
        word |= u64::from(byte) << (8 * (len % 8));
        len += 1;
        if len.is_multiple_of(8) {
            absorb(&mut v, word);
            word = 0;
        }
    }
    // The last word carries the message length, modulo 256, in its top byte.
    absorb(&mut v, word | (len as u64) << 56);
    v[2] ^= 0xFF;
    for _ in 0..3 {
        sip_round(&mut v);
    }
    v[0] ^ v[1] ^ v[2] ^ v[3]
}

fn absorb(v: &mut [u64; 4], word: u64) {
    v[3] ^= word;
    sip_round(v);
    v[0] ^= word;
}

fn sip_round(v: &mut [u64; 4]) {
    v[0] = v[0].wrapping_add(v[1]);
    v[1] = v[1].rotate_left(13) ^ v[0];
    v[0] = v[0].rotate_left(32);
    v[2] = v[2].wrapping_add(v[3]);
    v[3] = v[3].rotate_left(16) ^ v[2];
    v[0] = v[0].wrapping_add(v[3]);
    v[3] = v[3].rotate_left(21) ^ v[0];
    v[2] = v[2].wrapping_add(v[1]);
    v[1] = v[1].rotate_left(17) ^ v[2];
    v[2] = v[2].rotate_left(32);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::energy::EnergyKey;

    /// Values that released binaries wrote to WAL files. If one fails on any
    /// platform, some release wrote other hashes there. Do not edit the
    /// vectors: revisit the format instead (issue #568).
    #[test]
    fn wal_key_hash_matches_the_golden_vectors() {
        for (host, expected) in [
            ("", 0x3040_6ea5_23c5_3def),
            ("host-a", 0xca7a_efab_4d38_167a),
            ("node01.example.internal", 0x2bb7_9de5_b0cb_ab4a),
            (
                "a-rather-long-hostname-that-crosses-several-8-byte-blocks.example",
                0xd1d3_bde6_6854_8fd5,
            ),
        ] {
            assert_eq!(EnergyKey::cpu(host).host_hash(), expected, "{host:?}");
        }
        for (key, expected) in [
            (
                EnergyKey::gpu("h", "GPU-00000000-1111-2222-3333-444444444444"),
                0x7256_fb8c_2386_bc5a,
            ),
            (EnergyKey::gpu("h", "uuid-0"), 0x6246_eb05_0349_3692),
            (EnergyKey::cpu("h"), 0x3bc8_9835_ca6d_9267),
            (EnergyKey::chassis("h"), 0xe127_8997_873b_3072),
        ] {
            assert_eq!(key.device_hash(), expected, "{key:?}");
        }
    }

    #[test]
    fn parts_are_framed() {
        assert_ne!(wal_key_hash(&["ab", "c"]), wal_key_hash(&["a", "bc"]));
    }
}
