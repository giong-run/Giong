//! The hasher of the statement cache, keyed by SQL text.
//!
//! SipHash, the standard library's default, costs about 270 instructions
//! to hash a typical query's text, near 3% of a whole query. This one reads
//! eight bytes at a time. It does not resist chosen collisions the way
//! SipHash does, but it does not need to: the cache holds at most
//! `statement_cache_capacity` statements (256 by default), so even texts
//! made to collide only make a lookup compare against those, and the seed
//! is random per process, so collisions cannot be computed in advance.

use std::hash::{BuildHasher, Hasher};
use std::sync::OnceLock;

/// Builds [`SqlHasher`]s with the process's seed.
#[derive(Clone, Copy)]
pub(crate) struct SqlHash(u64);

impl Default for SqlHash {
    fn default() -> Self {
        static SEED: OnceLock<u64> = OnceLock::new();
        SqlHash(*SEED.get_or_init(|| std::collections::hash_map::RandomState::new().hash_one(0u64)))
    }
}

impl BuildHasher for SqlHash {
    type Hasher = SqlHasher;

    #[inline]
    fn build_hasher(&self) -> SqlHasher {
        SqlHasher(self.0)
    }
}

/// Multiply-rotate over 8-byte words, with a final mix.
pub(crate) struct SqlHasher(u64);

const K: u64 = 0x9e37_79b9_7f4a_7c15;

impl SqlHasher {
    #[inline(always)]
    fn add(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(26) ^ word).wrapping_mul(K);
    }
}

impl Hasher for SqlHasher {
    #[inline]
    fn finish(&self) -> u64 {
        // The table takes its bucket from the low bits and a tag from the
        // high ones: fold each into the other.
        let h = self.0 ^ (self.0 >> 29);
        h.wrapping_mul(K) ^ (h >> 32)
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for c in &mut chunks {
            self.add(u64::from_le_bytes(c.try_into().expect("eight bytes")));
        }
        let rest = chunks.remainder();
        if !rest.is_empty() {
            let mut last = [0u8; 8];
            last[..rest.len()].copy_from_slice(rest);
            // The length keeps "a" and "a\0" apart.
            self.add(u64::from_le_bytes(last) ^ ((rest.len() as u64) << 59));
        }
    }

    #[inline]
    fn write_u8(&mut self, n: u8) {
        self.add(u64::from(n));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(s: &str) -> u64 {
        SqlHash::default().hash_one(s)
    }

    #[test]
    fn texts_that_differ_hash_apart() {
        let texts = [
            "",
            "a",
            "a\0",
            "SELECT 1",
            "SELECT 2",
            "SELECT 1 ",
            "SELECT id, name FROM users WHERE id = $1",
            "SELECT id, name FROM users WHERE id = $2",
        ];
        let mut seen = std::collections::HashSet::new();
        for t in texts {
            assert!(seen.insert(hash(t)), "{t:?} collided");
            assert_eq!(hash(t), hash(t));
        }
    }

    #[test]
    fn buckets_spread() {
        // 4,096 similar texts over 256 buckets of the low bits, with fixed
        // seeds so the outcome does not change from run to run (the
        // process's seed is random). A bucket's count is about binomial with
        // mean 16 and standard deviation 4: with a random seed one bucket in
        // 256 passes 32 about one run in thirty, so the bound is three times
        // the share, which no uniform spread reaches but a hash that drops
        // bits does.
        for seed in [0, 1, 0x9e37_79b9_7f4a_7c15, u64::MAX] {
            let mut buckets = [0u32; 256];
            for i in 0..4096 {
                let h = SqlHash(seed).hash_one(format!("SELECT * FROM t WHERE id = {i}"));
                buckets[(h & 255) as usize] += 1;
            }
            assert!(buckets.iter().all(|&n| n <= 48), "seed {seed}: {buckets:?}");
        }
    }
}
