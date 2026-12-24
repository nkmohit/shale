//! A fast hasher for maps with random ids as keys.

use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hasher};

/// Non-cryptographic per-map randomly-seeded hasher for 16-byte UUID keys (`MessageId`).
///
/// Avoids SipHash overhead on deep (10,000+ node) traversals while keeping `shale-core`
/// dependency-free (verified by `stress_and_opt::linear_10k_tree_traversal_subtree_map_search_and_branch_switch`).
/// This is **not** a cryptographic HashDoS-resistant hasher and is only used for
/// internally indexed `MessageId` maps.
#[derive(Clone, Debug)]
pub(crate) struct FastIdBuildHasher {
    seed: u64,
}

impl Default for FastIdBuildHasher {
    fn default() -> Self {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(0x9E37_79B9_7F4A_7C15);
        Self {
            seed: hasher.finish(),
        }
    }
}

impl BuildHasher for FastIdBuildHasher {
    type Hasher = FastIdHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        FastIdHasher { state: self.seed }
    }
}

pub(crate) struct FastIdHasher {
    state: u64,
}

impl FastIdHasher {
    const K: u64 = 0x517C_C1B7_2722_0A95;

    #[inline]
    fn mix(&mut self, word: u64) {
        self.state = (self.state.rotate_left(5) ^ word).wrapping_mul(Self::K);
    }
}

impl Hasher for FastIdHasher {
    #[inline]
    fn finish(&self) -> u64 {
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z ^ (z >> 27)
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        if bytes.len() == 16 {
            let lo = u64::from_ne_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]);
            let hi = u64::from_ne_bytes([
                bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14],
                bytes[15],
            ]);
            self.mix(lo);
            self.mix(hi);
            return;
        }
        let (chunks, rem) = bytes.as_chunks::<8>();
        for &chunk in chunks {
            self.mix(u64::from_ne_bytes(chunk));
        }
        if !rem.is_empty() {
            let mut tail = 0u64;
            for (idx, &b) in rem.iter().enumerate() {
                tail |= u64::from(b) << (idx * 8);
            }
            self.mix(tail);
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.mix(u64::from(i));
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.mix(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.mix(i as u64);
    }
}

pub(super) type IdMap<K, V> = HashMap<K, V, FastIdBuildHasher>;
pub(crate) type IdSet<K> = HashSet<K, FastIdBuildHasher>;
