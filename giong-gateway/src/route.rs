//! What [`Policy::PrefixAffinity`](crate::Policy::PrefixAffinity) routes
//! on: the prompt cut into blocks, each block's hash covering every byte
//! before it, and a table of which engine was last sent each block.
//!
//! An engine keeps the prompt it last worked on in its slots (its KV
//! cache), and answers a prompt that starts the same way without reading
//! that part again. An agent sends its whole conversation every turn, each
//! turn the last one plus a few messages, so the longest block of a turn
//! that the table knows names the engine that read the turn before. A new
//! conversation has no known block but its first (most often the start of
//! a system prompt that many conversations share); the pool sends it by
//! consistent hashing of that block, so conversations of one agent meet on
//! one engine until it is busier than the others (bounded loads), and
//! spread from there.
//!
//! The hashes are keyed with a random number per gateway, so a client
//! cannot choose prompts that hash alike. A collision only costs the cache:
//! the engine reads the whole prompt, as without the gateway.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::ops::Range;

/// The bytes of one block.
pub(crate) const BLOCK: usize = 512;
/// The most blocks hashed: the first 256 KiB of a prompt. Past that the
/// engine's cache rarely decides where a turn should go.
pub(crate) const MAX_BLOCKS: usize = 512;
/// The most blocks one table generation remembers; two generations are
/// kept, so between 32 and 64 thousand (16 to 32 MiB of prompts).
const GENERATION: usize = 1 << 15;

const K0: u64 = 0x9E37_79B9_7F4A_7C15;
const K1: u64 = 0xD6E8_FEB8_6659_FD93;
const K2: u64 = 0xA076_1D64_78BD_642F;
const K3: u64 = 0xE703_7ED1_A0B4_28DB;

/// The high and low halves of the 128-bit product, folded together.
#[inline]
fn fold(a: u64, b: u64) -> u64 {
    let r = u128::from(a) * u128::from(b);
    (r as u64) ^ ((r >> 64) as u64)
}

#[inline]
fn word(b: &[u8]) -> u64 {
    let mut w = [0u8; 8];
    w.copy_from_slice(&b[..8]);
    u64::from_le_bytes(w)
}

/// The secret of each lane, xor-ed into the words before they are
/// multiplied, as XXH3 does.
const SECRET: [u64; 8] = [
    0xBE4B_A423_396C_FEB8,
    0x1CAD_21F7_2C81_017C,
    0xDB97_9083_E96D_D4DE,
    0x1F67_B3B7_A4A4_4072,
    0x78E5_C0CC_4EE6_79CB,
    0x2172_FFCC_7DD0_5A82,
    0x8E2E_A7E4_ACC8_A2B4,
    0xC7B4_ABC5_D0A2_D290,
];

/// The hash of one block, `prev` being the hash of the block before it
/// (or the key, for the first). The block is read in stripes of 64 bytes
/// into eight lanes, XXH3's accumulation (each word xor its lane's secret,
/// its two halves multiplied, the word itself added to the next lane),
/// which the compiler turns into vector multiplies; the lanes are then
/// folded together with `prev` and the length.
fn block_hash(prev: u64, block: &[u8]) -> u64 {
    let mut acc = [prev ^ K0, prev ^ K1, prev ^ K2, prev ^ K3, K0, K1, K2, K3];
    let mut stripes = block.chunks_exact(64);
    for s in &mut stripes {
        stripe(&mut acc, s);
    }
    let rest = stripes.remainder();
    if !rest.is_empty() {
        let mut tail = [0u8; 64];
        tail[..rest.len()].copy_from_slice(rest);
        stripe(&mut acc, &tail);
    }
    let h = fold(acc[0] ^ SECRET[0], acc[1] ^ prev)
        ^ fold(acc[2] ^ SECRET[2], acc[3] ^ K1)
        ^ fold(acc[4] ^ SECRET[4], acc[5] ^ K2)
        ^ fold(acc[6] ^ SECRET[6], acc[7] ^ K3);
    fold(h ^ block.len() as u64, K3 ^ prev)
}

#[inline(always)]
fn stripe(acc: &mut [u64; 8], s: &[u8]) {
    let mut words = [0u64; 8];
    for (w, b) in words.iter_mut().zip(s.chunks_exact(8)) {
        *w = word(b);
    }
    for i in 0..8 {
        let keyed = words[i] ^ SECRET[i];
        acc[i ^ 1] = acc[i ^ 1].wrapping_add(words[i]);
        acc[i] = acc[i].wrapping_add((keyed & 0xFFFF_FFFF).wrapping_mul(keyed >> 32));
    }
}

/// The prompt of a request as the routing sees it: the hash of each full
/// block, in order, and of the bytes after the last full block.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Prompt {
    /// The chained hash of each full block.
    pub(crate) blocks: Vec<u64>,
    /// The chained hash of the bytes after the last full block (the whole
    /// prompt when it is shorter than a block), or `None` when there are
    /// none or the prompt was cut at [`MAX_BLOCKS`].
    pub(crate) tail: Option<u64>,
}

impl Prompt {
    /// Cuts the bytes at `spans` of `body`, read as one string in order,
    /// into blocks and hashes them with `key`.
    pub(crate) fn new(key: u64, body: &[u8], spans: &[Option<Range<usize>>]) -> Prompt {
        let mut out = Prompt::default();
        let mut buf = [0u8; BLOCK];
        let mut fill = 0;
        let mut prev = key;
        for span in spans.iter().flatten() {
            let mut bytes = &body[span.clone()];
            while !bytes.is_empty() {
                if out.blocks.len() == MAX_BLOCKS {
                    return out;
                }
                if fill == 0 && bytes.len() >= BLOCK {
                    // Whole blocks straight from the body.
                    prev = block_hash(prev, &bytes[..BLOCK]);
                    out.blocks.push(prev);
                    bytes = &bytes[BLOCK..];
                    continue;
                }
                let n = (BLOCK - fill).min(bytes.len());
                buf[fill..fill + n].copy_from_slice(&bytes[..n]);
                fill += n;
                bytes = &bytes[n..];
                if fill == BLOCK {
                    prev = block_hash(prev, &buf);
                    out.blocks.push(prev);
                    fill = 0;
                }
            }
        }
        if fill > 0 && out.blocks.len() < MAX_BLOCKS {
            out.tail = Some(block_hash(prev, &buf[..fill]));
        }
        out
    }

    /// The key to place a request with no known block by: its first
    /// block, or its tail when it has no full block.
    pub(crate) fn first(&self) -> Option<u64> {
        self.blocks.first().copied().or(self.tail)
    }
}

/// One hash of the bytes at `spans` of `body`, read as one string in
/// order (its first 256 KiB): the last link of [`Prompt`]'s chain.
pub(crate) fn digest(key: u64, body: &[u8], spans: &[Option<Range<usize>>]) -> u64 {
    let prompt = Prompt::new(key, body, spans);
    prompt.tail.or(prompt.blocks.last().copied()).unwrap_or(key)
}

/// The hash of `bytes` after `prev`, the hash of what came before them.
pub(crate) fn chain(prev: u64, bytes: &[u8]) -> u64 {
    block_hash(prev, bytes)
}

/// A random key for one gateway's hashes.
pub(crate) fn random_key() -> u64 {
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(K0);
    h.finish()
}

/// Rank of `backend` for `key` in rendezvous (highest random weight)
/// hashing: each key orders the backends its own way, and removing a
/// backend moves only the keys that ranked it first.
pub(crate) fn rank(key: u64, backend: usize) -> u64 {
    fold(key ^ (backend as u64).wrapping_mul(K1), K2)
}

/// Which backend was last sent each block, for the last 32 to 64
/// thousand blocks.
#[derive(Default)]
pub(crate) struct Affinity {
    new: HashMap<u64, u32, Same>,
    old: HashMap<u64, u32, Same>,
}

impl Affinity {
    /// The backend that was sent the longest block of `prompt` the table
    /// knows, and how many blocks that covers.
    pub(crate) fn find(&self, prompt: &Prompt) -> Option<(usize, usize)> {
        // The tail first: the same prompt again (a retry) goes back whole.
        let at = |h: &u64| self.new.get(h).or_else(|| self.old.get(h)).copied();
        if let Some(b) = prompt.tail.as_ref().and_then(at) {
            return Some((b as usize, prompt.blocks.len() + 1));
        }
        for (i, h) in prompt.blocks.iter().enumerate().rev() {
            if let Some(b) = at(h) {
                return Some((b as usize, i + 1));
            }
        }
        None
    }

    /// Notes that `prompt` went to `backend`.
    pub(crate) fn note(&mut self, prompt: &Prompt, backend: usize) {
        let b = backend as u32;
        for &h in prompt.blocks.iter().chain(&prompt.tail) {
            if self.new.len() >= GENERATION {
                self.old = std::mem::take(&mut self.new);
            }
            self.new.insert(h, b);
        }
    }

    /// Blocks remembered.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.new.len() + self.old.len()
    }
}

/// The keys are hashes already: used as they are.
#[derive(Default, Clone, Copy)]
pub(crate) struct Same;

impl BuildHasher for Same {
    type Hasher = SameHasher;
    fn build_hasher(&self) -> SameHasher {
        SameHasher(0)
    }
}

pub(crate) struct SameHasher(u64);

impl Hasher for SameHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        // Only `write_u64` is called for `u64` keys.
        for &b in bytes {
            self.0 = self.0.rotate_left(8) ^ u64::from(b);
        }
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = n;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt(text: &str) -> Prompt {
        Prompt::new(7, text.as_bytes(), &[Some(0..text.len())])
    }

    #[test]
    fn a_longer_turn_shares_the_blocks_of_the_one_before() {
        let turn1 = "s".repeat(BLOCK * 3 + 100);
        let turn2 = format!("{turn1}{}", "t".repeat(BLOCK * 2));
        let (a, b) = (prompt(&turn1), prompt(&turn2));
        assert_eq!(a.blocks.len(), 3);
        assert_eq!(b.blocks.len(), 5);
        assert_eq!(a.blocks[..], b.blocks[..3]);
        assert_ne!(a.blocks[2], b.blocks[3]);
        assert!(a.tail.is_some());
        assert_eq!(b.tail, prompt(&turn2).tail);
        // The same bytes split across spans hash as one string.
        let split = Prompt::new(
            7,
            turn2.as_bytes(),
            &[
                Some(0..10),
                None,
                Some(10..BLOCK + 3),
                Some(BLOCK + 3..turn2.len()),
            ],
        );
        assert_eq!(split, b);
        // Another key, other hashes.
        assert_ne!(Prompt::new(8, turn1.as_bytes(), &[Some(0..turn1.len())]), a);
        // An empty prompt has nothing to route on.
        assert_eq!(prompt("").first(), None);
        assert_eq!(prompt("hi").first(), prompt("hi").tail);
    }

    #[test]
    fn a_long_prompt_is_cut_at_max_blocks() {
        let p = prompt(&"x".repeat(BLOCK * (MAX_BLOCKS + 2)));
        assert_eq!(p.blocks.len(), MAX_BLOCKS);
        assert_eq!(p.tail, None);
    }

    #[test]
    fn the_table_finds_the_longest_known_block() {
        let mut t = Affinity::default();
        let turn1 = prompt(&"a".repeat(BLOCK * 2 + 5));
        let turn2 = prompt(&format!(
            "{}{}",
            "a".repeat(BLOCK * 2 + 5),
            "b".repeat(BLOCK)
        ));
        let other = prompt(&"c".repeat(BLOCK * 4));
        assert_eq!(t.find(&turn1), None);
        t.note(&turn1, 1);
        t.note(&other, 0);
        assert_eq!(t.find(&turn1), Some((1, 3)));
        assert_eq!(t.find(&turn2), Some((1, 2)));
        assert_eq!(t.find(&other), Some((0, 4)));
        t.note(&turn2, 2);
        assert_eq!(t.find(&turn2), Some((2, 4)));
        // The exact turn 1 again still goes where it went.
        assert_eq!(t.find(&turn1), Some((1, 3)));
    }

    #[test]
    fn the_table_stays_bounded() {
        let mut t = Affinity::default();
        for i in 0..(GENERATION * 3) as u64 {
            t.note(
                &Prompt {
                    blocks: vec![i],
                    tail: None,
                },
                0,
            );
        }
        assert!(t.len() <= 2 * GENERATION, "{}", t.len());
    }

    #[test]
    fn rendezvous_moves_only_the_keys_of_a_removed_backend() {
        let first = |key: u64, n: &[usize]| *n.iter().max_by_key(|&&b| rank(key, b)).unwrap();
        let (all, less) = ([0, 1, 2, 3], [0, 1, 3]);
        let mut moved = 0;
        let mut spread = [0; 4];
        for key in 0..4000u64 {
            let key = fold(key, K0);
            let a = first(key, &all);
            spread[a] += 1;
            if a != 2 {
                assert_eq!(first(key, &less), a);
            } else {
                moved += 1;
            }
        }
        assert!(moved > 800 && moved < 1200, "{moved}");
        assert!(spread.iter().all(|&n| n > 800), "{spread:?}");
    }
}

#[cfg(test)]
mod timing {
    use super::*;

    /// `cargo test --release -p giong-gateway time_prompt_hashing -- --ignored --nocapture`:
    /// the cost of cutting a 34 KB prompt into blocks and finding it in a
    /// table of a thousand conversations.
    #[test]
    #[ignore]
    fn time_prompt_hashing() {
        let text: String = (0..34_000)
            .map(|i| char::from(b'a' + (i * 7 % 26) as u8))
            .collect();
        let span = [Some(0..text.len())];
        let mut t = Affinity::default();
        for k in 0..1000u64 {
            t.note(&Prompt::new(k, text.as_bytes(), &span), (k % 4) as usize);
        }
        let n = 20_000;
        let start = std::time::Instant::now();
        let mut found = 0;
        for _ in 0..n {
            let p = Prompt::new(3, std::hint::black_box(text.as_bytes()), &span);
            found += t.find(&p).map_or(0, |(_, b)| b);
        }
        let per = start.elapsed() / n;
        println!("34 KB prompt: {per:?} per hash and lookup ({found})");
    }
}
