//! The check of a record: SipHash-1-3 (Aumasson and Bernstein, 2012), keyed
//! with random bytes that each journal file has in its header.
//!
//! A keyed hash rather than a CRC, because the bytes of a step's value may
//! come from anyone. Without the key nobody can write a value that holds
//! something that passes for a record of this file, nor one whose check
//! stays right when a crash loses a sector of it (a CRC is linear: a sector
//! that is a multiple of its polynomial can be zeroed unnoticed). It is also
//! faster than a CRC-32C from tables.

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;

/// What a file's records are checked with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Key([u64; 2]);

impl Key {
    /// A key nobody can guess: hashes under the standard library's
    /// `RandomState`, which takes its own key from the operating system.
    pub(super) fn random() -> Key {
        let state = RandomState::new();
        Key([state.hash_one(0u8), state.hash_one(1u8)])
    }

    pub(super) fn from_bytes(bytes: [u8; 16]) -> Key {
        let (a, b) = bytes.split_at(8);
        Key([word(a), word(b)])
    }

    pub(super) fn to_bytes(self) -> [u8; 16] {
        let mut out = [0; 16];
        out[..8].copy_from_slice(&self.0[0].to_le_bytes());
        out[8..].copy_from_slice(&self.0[1].to_le_bytes());
        out
    }

    /// A hash of bytes that come in pieces.
    pub(super) fn hasher(&self) -> Hasher {
        let [k0, k1] = self.0;
        Hasher {
            v: [
                k0 ^ 0x736f_6d65_7073_6575,
                k1 ^ 0x646f_7261_6e64_6f6d,
                k0 ^ 0x6c79_6765_6e65_7261,
                k1 ^ 0x7465_6462_7974_6573,
            ],
            part: 0,
            len: 0,
        }
    }

    /// The hash of `bytes`.
    pub(super) fn hash(&self, bytes: &[u8]) -> u64 {
        let mut h = self.hasher();
        h.write(bytes);
        h.finish()
    }
}

/// Up to eight bytes as a number, the first the lowest.
fn word(bytes: &[u8]) -> u64 {
    match bytes.try_into() {
        Ok(b) => u64::from_le_bytes(b),
        Err(_) => bytes.iter().rev().fold(0, |w, &b| w << 8 | u64::from(b)),
    }
}

/// A SipHash-1-3 in progress.
#[derive(Clone)]
pub(super) struct Hasher {
    v: [u64; 4],
    /// The `len % 8` bytes that do not make a word yet.
    part: u64,
    len: u64,
}

impl Hasher {
    pub(super) fn write(&mut self, mut bytes: &[u8]) {
        let have = (self.len % 8) as usize;
        self.len = self.len.wrapping_add(bytes.len() as u64);
        if have > 0 {
            let (head, rest) = bytes.split_at(bytes.len().min(8 - have));
            self.part |= word(head) << (8 * have);
            if have + head.len() < 8 {
                return;
            }
            compress(&mut self.v, self.part);
            bytes = rest;
        }
        let mut words = bytes.chunks_exact(8);
        // A local copy, so that the loop keeps it in registers.
        let mut v = self.v;
        for w in &mut words {
            compress(&mut v, word(w));
        }
        self.v = v;
        self.part = word(words.remainder());
    }

    pub(super) fn finish(mut self) -> u64 {
        compress(&mut self.v, self.len << 56 | self.part);
        self.v[2] ^= 0xff;
        for _ in 0..3 {
            round(&mut self.v);
        }
        self.v.iter().fold(0, |x, v| x ^ v)
    }
}

#[inline(always)]
fn compress(v: &mut [u64; 4], word: u64) {
    v[3] ^= word;
    round(v);
    v[0] ^= word;
}

#[inline(always)]
fn round(v: &mut [u64; 4]) {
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
