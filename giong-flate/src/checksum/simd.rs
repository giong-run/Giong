//! The checksums with the processor's vector instructions, where it has
//! them: CRC-32 by carry-less multiplication, folding 128 bytes a round
//! with PCLMULQDQ or 512 with VPCLMULQDQ on AVX-512 registers (Intel,
//! "Fast CRC Computation for Generic Polynomials Using PCLMULQDQ
//! Instruction", 2009), and Adler-32 with AVX2, 64 bytes a round, or
//! AVX512-VNNI, 256. The AVX-512 copies need Rust 1.89 (`giong_avx512`,
//! set by build.rs).
//!
//! This is the crate's only module of `unsafe` code (the other `unsafe` is
//! one call into the decoder's BMI2 fast loop, `Inflate::fast`): each function here
//! is compiled for instructions an x86-64 processor may lack, and is only
//! called after the processor said it has them. The loads read arrays of
//! 16 or 64 bytes the caller has bounds-checked, and one masked load reads
//! only the bytes of `data` its mask selects. Everything is checked
//! against the table versions in `super` (tests, under Miri too, and the
//! fuzz targets' round trips).

#![allow(unsafe_code)]

#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;

/// The CRC register `c` after `bytes` by carry-less multiplication, or
/// `None` where that is not available or `bytes` is too short for it.
#[inline]
pub(super) fn crc32(c: u32, bytes: &[u8]) -> Option<u32> {
    #[cfg(all(target_arch = "x86_64", giong_avx512))]
    #[allow(clippy::incompatible_msrv)] // Rust 1.89+ only (`giong_avx512`).
    if bytes.len() >= 256
        && std::is_x86_feature_detected!("vpclmulqdq")
        && std::is_x86_feature_detected!("avx512f")
        && std::is_x86_feature_detected!("avx512vl")
        && std::is_x86_feature_detected!("pclmulqdq")
        && std::is_x86_feature_detected!("ssse3")
        && std::is_x86_feature_detected!("sse4.1")
    {
        // SAFETY: the processor has every feature the function is
        // compiled for (asked just above), and `bytes` holds at least 256
        // bytes.
        return Some(unsafe { crc32_vpclmul(c, bytes) });
    }
    #[cfg(target_arch = "x86_64")]
    if bytes.len() >= 64
        && std::is_x86_feature_detected!("pclmulqdq")
        && std::is_x86_feature_detected!("ssse3")
        && std::is_x86_feature_detected!("sse4.1")
    {
        // SAFETY: the processor has PCLMULQDQ, SSSE3 and SSE4.1 (asked
        // just above), and `bytes` holds at least 64 bytes.
        return Some(unsafe { crc32_clmul(c, bytes) });
    }
    let _ = (c, bytes);
    None
}

/// Adler-32's sums after `bytes` with AVX512-VNNI or AVX2, or `None` where
/// neither is available or `bytes` is short.
#[inline]
pub(super) fn adler32(a: u32, b: u32, bytes: &[u8]) -> Option<(u32, u32)> {
    #[cfg(all(target_arch = "x86_64", giong_avx512))]
    #[allow(clippy::incompatible_msrv)] // Rust 1.89+ only (`giong_avx512`).
    if bytes.len() >= 128
        && std::is_x86_feature_detected!("avx512f")
        && std::is_x86_feature_detected!("avx512bw")
        && std::is_x86_feature_detected!("avx512vnni")
    {
        // SAFETY: the processor has AVX-512F, AVX-512BW and AVX512-VNNI
        // (asked just above).
        return Some(unsafe { adler32_vnni(a, b, bytes) });
    }
    #[cfg(target_arch = "x86_64")]
    if bytes.len() >= 64 && std::is_x86_feature_detected!("avx2") {
        // SAFETY: the processor has AVX2 (asked just above).
        return Some(unsafe { adler32_avx2(a, b, bytes) });
    }
    let _ = (a, b, bytes);
    None
}

// The folding constants for the reflected polynomial 0xEDB88320:
// x^(32*128+32) and x^(32*128-32) mod P (512 bytes ahead), x^(16*128+32)
// and x^(16*128-32) mod P (256 bytes ahead), the same for 12, 3 and 2
// blocks of 16 bytes (192, 48 and 32 bytes ahead), x^(8*128+32) and x^(8*128-32) mod P (128 bytes ahead), x^(4*128+32) and
// x^(4*128-32) mod P (64 bytes ahead), x^(128+32) and x^(128-32) mod P (16
// bytes ahead), x^64 mod P, then P and floor(x^64 / P) for the Barrett
// reduction, all bit-reflected and shifted left by one.
#[cfg(all(target_arch = "x86_64", giong_avx512))]
const K32A: i64 = 0x0_1072_db28;
#[cfg(all(target_arch = "x86_64", giong_avx512))]
const K32B: i64 = 0x1_d741_f35c;
#[cfg(all(target_arch = "x86_64", giong_avx512))]
const K12A: i64 = 0x1_821d_8bc0;
#[cfg(all(target_arch = "x86_64", giong_avx512))]
const K12B: i64 = 0x1_2e95_8ac4;
#[cfg(all(target_arch = "x86_64", giong_avx512))]
const K03A: i64 = 0x0_3db1_ecdc;
#[cfg(all(target_arch = "x86_64", giong_avx512))]
const K03B: i64 = 0x1_7435_9406;
#[cfg(all(target_arch = "x86_64", giong_avx512))]
const K02A: i64 = 0x0_f1da_05aa;
#[cfg(all(target_arch = "x86_64", giong_avx512))]
const K02B: i64 = 0x1_5a54_6366;
#[cfg(all(target_arch = "x86_64", giong_avx512))]
const K16A: i64 = 0x1_1542_778a;
#[cfg(all(target_arch = "x86_64", giong_avx512))]
const K16B: i64 = 0x1_322d_1430;
#[cfg(target_arch = "x86_64")]
const K8A: i64 = 0x1_e88e_f372;
#[cfg(target_arch = "x86_64")]
const K8B: i64 = 0x1_4a7f_e880;
#[cfg(target_arch = "x86_64")]
const K1: i64 = 0x1_5444_2bd4;
#[cfg(target_arch = "x86_64")]
const K2: i64 = 0x1_c6e4_1596;
#[cfg(target_arch = "x86_64")]
const K3: i64 = 0x1_7519_97d0;
#[cfg(target_arch = "x86_64")]
const K4: i64 = 0x0_ccaa_009e;
#[cfg(target_arch = "x86_64")]
const K5: i64 = 0x1_63cd_6124;
#[cfg(target_arch = "x86_64")]
const P_X: i64 = 0x1_db71_0641;
#[cfg(target_arch = "x86_64")]
const U_PRIME: i64 = 0x1_f701_1641;

/// The CRC register `c` (inverted, as [`super::Crc32`] keeps it) after
/// `data`, of 64 bytes or more.
///
/// # Safety
///
/// The processor must have PCLMULQDQ, SSSE3 and SSE4.1, and `data` must
/// hold at least 64 bytes.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "pclmulqdq,sse2,ssse3,sse4.1")]
unsafe fn crc32_clmul(c: u32, data: &[u8]) -> u32 {
    assert!(data.len() >= 64, "64 bytes or more");
    let mut blocks = data.chunks_exact(16);
    let mut next = || {
        let b: &[u8; 16] = blocks
            .next()
            .expect("checked length")
            .try_into()
            .expect("16 bytes");
        // SAFETY: `b` is 16 readable bytes; the load is unaligned.
        _mm_loadu_si128(b.as_ptr().cast())
    };
    let mut x3 = next();
    let mut x2 = next();
    let mut x1 = next();
    let mut x0 = next();
    x3 = _mm_xor_si128(x3, _mm_cvtsi32_si128(c as i32));

    let k1k2 = _mm_set_epi64x(K2, K1);
    let mut left = data.len() - 64;
    if left >= 64 {
        // Eight registers, 128 bytes a round: twice the multiplications
        // in flight.
        let mut y3 = next();
        let mut y2 = next();
        let mut y1 = next();
        let mut y0 = next();
        left -= 64;
        let k8 = _mm_set_epi64x(K8B, K8A);
        while left >= 128 {
            x3 = fold(x3, next(), k8);
            x2 = fold(x2, next(), k8);
            x1 = fold(x1, next(), k8);
            x0 = fold(x0, next(), k8);
            y3 = fold(y3, next(), k8);
            y2 = fold(y2, next(), k8);
            y1 = fold(y1, next(), k8);
            y0 = fold(y0, next(), k8);
            left -= 128;
        }
        // The first four carried 64 bytes ahead onto the second four.
        x3 = fold(x3, y3, k1k2);
        x2 = fold(x2, y2, k1k2);
        x1 = fold(x1, y1, k1k2);
        x0 = fold(x0, y0, k1k2);
    }
    while left >= 64 {
        x3 = fold(x3, next(), k1k2);
        x2 = fold(x2, next(), k1k2);
        x1 = fold(x1, next(), k1k2);
        x0 = fold(x0, next(), k1k2);
        left -= 64;
    }
    let k3k4 = _mm_set_epi64x(K4, K3);
    let mut x = fold(x3, x2, k3k4);
    x = fold(x, x1, k3k4);
    x = fold(x, x0, k3k4);
    finish(x, data, data.len() - left)
}

/// The CRC register after `x`, the state of `data[..at]` folded, and then
/// the rest of `data`: its 16-byte blocks folded on, then the last bytes
/// that do not fill 16.
///
/// # Safety
///
/// The processor must have PCLMULQDQ and SSE4.1, and `data` must hold at
/// least 16 bytes.
#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "pclmulqdq,sse2,ssse3,sse4.1")]
unsafe fn finish(mut x: __m128i, data: &[u8], at: usize) -> u32 {
    let k3k4 = _mm_set_epi64x(K4, K3);
    let mut blocks = data[at..].chunks_exact(16);
    for b in &mut blocks {
        let b: &[u8; 16] = b.try_into().expect("16 bytes");
        // SAFETY: `b` is 16 readable bytes; the load is unaligned.
        x = fold(x, _mm_loadu_si128(b.as_ptr().cast()), k3k4);
    }
    let r = blocks.remainder().len();
    if r > 0 {
        // The 16 + r bytes left (`x`, then `r` of data) as two blocks,
        // after 16 - r zeros: the first `r` bytes of `x` shifted to the
        // top of a block of zeros, folded onto the rest of `x` and the
        // `r` bytes, which are the last of the last 16 of `data`.
        let last: &[u8; 16] = data[data.len() - 16..].try_into().expect("16 bytes");
        let up: &[u8; 16] = SHIFT[r..r + 16].try_into().expect("16 bytes");
        let down: &[u8; 16] = SHIFT[16 + r..32 + r].try_into().expect("16 bytes");
        // SAFETY: each is 16 readable bytes; the loads are unaligned.
        let (last, up, down) = (
            _mm_loadu_si128(last.as_ptr().cast()),
            _mm_loadu_si128(up.as_ptr().cast()),
            _mm_loadu_si128(down.as_ptr().cast()),
        );
        let first = _mm_shuffle_epi8(x, up);
        // `down` has its top bit set where the data's bytes go.
        let second = _mm_blendv_epi8(_mm_shuffle_epi8(x, down), last, down);
        x = fold(first, second, k3k4);
    }

    // 128 bits to 64, then the Barrett reduction to 32.
    let low32 = _mm_set_epi32(0, 0, 0, !0);
    let x = _mm_xor_si128(_mm_clmulepi64_si128(x, k3k4, 0x10), _mm_srli_si128(x, 8));
    let x = _mm_xor_si128(
        _mm_clmulepi64_si128(_mm_and_si128(x, low32), _mm_set_epi64x(0, K5), 0x00),
        _mm_srli_si128(x, 4),
    );
    let pu = _mm_set_epi64x(U_PRIME, P_X);
    let t1 = _mm_clmulepi64_si128(_mm_and_si128(x, low32), pu, 0x10);
    let t2 = _mm_clmulepi64_si128(_mm_and_si128(t1, low32), pu, 0x00);
    _mm_extract_epi32(_mm_xor_si128(x, t2), 1) as u32
}

/// [`crc32_clmul`] on AVX-512 registers: eight of them, 512 bytes a round,
/// each register four 16-byte lanes folded as the 16-byte code folds one.
///
/// # Safety
///
/// The processor must have AVX-512F, AVX-512VL, VPCLMULQDQ, PCLMULQDQ,
/// SSSE3 and SSE4.1, and `data` must hold at least 256 bytes.
#[cfg(all(target_arch = "x86_64", giong_avx512))]
#[allow(clippy::incompatible_msrv)] // Rust 1.89+ only (`giong_avx512`).
#[target_feature(enable = "avx512f,avx512vl,vpclmulqdq,pclmulqdq,sse2,ssse3,sse4.1")]
unsafe fn crc32_vpclmul(c: u32, data: &[u8]) -> u32 {
    assert!(data.len() >= 256, "256 bytes or more");
    // A load that crosses a cache line costs two, so the loads start at a
    // multiple of 64 bytes. The `head` bytes before it are folded 16 at a
    // time into one block, which becomes the last lane of the first
    // register, after zeros: zeros before the data change nothing in a
    // CRC (they are the highest terms of its polynomial). When `head` is
    // not a multiple of 16, its first block is its first `r` bytes after
    // 16 - r zeros, which needs `r` of 4 or more to hold the register.
    // Below `ALIGN_FROM` bytes, the folds of the head cost more time than
    // the loads that cross lines.
    const ALIGN_FROM: usize = 2048;
    let head = data.as_ptr().align_offset(64);
    let r = head % 16;
    let (first, data) = if head != 0 && (r == 0 || r >= 4) && data.len() >= ALIGN_FROM {
        let b: &[u8; 16] = data[..16].try_into().expect("16 bytes");
        // SAFETY: `b` is 16 readable bytes; the load is unaligned.
        let mut x = _mm_xor_si128(
            _mm_loadu_si128(b.as_ptr().cast()),
            _mm_cvtsi32_si128(c as i32),
        );
        let mut at = 16;
        if r != 0 {
            let up: &[u8; 16] = SHIFT[r..r + 16].try_into().expect("16 bytes");
            // SAFETY: `up` is 16 readable bytes; the load is unaligned.
            x = _mm_shuffle_epi8(x, _mm_loadu_si128(up.as_ptr().cast()));
            at = r;
        }
        let k3k4 = _mm_set_epi64x(K4, K3);
        while at < head {
            let b: &[u8; 16] = data[at..at + 16].try_into().expect("16 bytes");
            // SAFETY: `b` is 16 readable bytes; the load is unaligned.
            x = fold(x, _mm_loadu_si128(b.as_ptr().cast()), k3k4);
            at += 16;
        }
        (
            _mm512_inserti32x4(_mm512_setzero_si512(), x, 3),
            &data[head..],
        )
    } else {
        let b: &[u8; 64] = data[..64].try_into().expect("64 bytes");
        // SAFETY: `b` is 64 readable bytes; the load is unaligned.
        let z = _mm512_loadu_si512(b.as_ptr().cast());
        (
            _mm512_xor_si512(z, _mm512_maskz_set1_epi32(1, c as i32)),
            &data[64..],
        )
    };
    let mut blocks = data.chunks_exact(64);
    let mut next = || {
        let b: &[u8; 64] = blocks
            .next()
            .expect("checked length")
            .try_into()
            .expect("64 bytes");
        // SAFETY: `b` is 64 readable bytes; the load is unaligned.
        _mm512_loadu_si512(b.as_ptr().cast())
    };
    let mut z0 = first;
    let mut z1 = next();
    let mut z2 = next();
    let mut z3 = next();
    let mut left = data.len() - 192;
    let k16 = _mm512_broadcast_i32x4(_mm_set_epi64x(K16B, K16A));
    if left >= 256 {
        // Eight registers, 512 bytes a round: twice the multiplications
        // in flight.
        let mut y0 = next();
        let mut y1 = next();
        let mut y2 = next();
        let mut y3 = next();
        left -= 256;
        let k32 = _mm512_broadcast_i32x4(_mm_set_epi64x(K32B, K32A));
        while left >= 512 {
            z0 = fold512(z0, next(), k32);
            z1 = fold512(z1, next(), k32);
            z2 = fold512(z2, next(), k32);
            z3 = fold512(z3, next(), k32);
            y0 = fold512(y0, next(), k32);
            y1 = fold512(y1, next(), k32);
            y2 = fold512(y2, next(), k32);
            y3 = fold512(y3, next(), k32);
            left -= 512;
        }
        // The first four carried 256 bytes ahead onto the second four.
        z0 = fold512(z0, y0, k16);
        z1 = fold512(z1, y1, k16);
        z2 = fold512(z2, y2, k16);
        z3 = fold512(z3, y3, k16);
    }
    while left >= 256 {
        z0 = fold512(z0, next(), k16);
        z1 = fold512(z1, next(), k16);
        z2 = fold512(z2, next(), k16);
        z3 = fold512(z3, next(), k16);
        left -= 256;
    }
    // The four registers to one, at the place of the last: each carried
    // ahead by its distance from it, all at once.
    let k12 = _mm512_broadcast_i32x4(_mm_set_epi64x(K12B, K12A));
    let k8 = _mm512_broadcast_i32x4(_mm_set_epi64x(K8B, K8A));
    let k4 = _mm512_broadcast_i32x4(_mm_set_epi64x(K2, K1));
    let mut z = _mm512_ternarylogic_epi64(
        fold512(z0, z3, k12),
        fold512(z1, _mm512_setzero_si512(), k8),
        fold512(z2, _mm512_setzero_si512(), k4),
        0x96,
    );
    while left >= 64 {
        z = fold512(z, next(), k4);
        left -= 64;
    }
    // The four lanes to one, the same way: the first three carried 48, 32
    // and 16 bytes ahead (the last lane's keys are zero, so it is kept as
    // it is).
    let keys = _mm512_set_epi64(0, 0, K4, K3, K02B, K02A, K03B, K03A);
    let t = _mm512_ternarylogic_epi64(
        _mm512_clmulepi64_epi128(z, keys, 0x00),
        _mm512_clmulepi64_epi128(z, keys, 0x11),
        _mm512_maskz_mov_epi64(0xc0, z),
        0x96,
    );
    let x = _mm_xor_si128(
        _mm_xor_si128(
            _mm512_extracti32x4_epi32(t, 0),
            _mm512_extracti32x4_epi32(t, 1),
        ),
        _mm_xor_si128(
            _mm512_extracti32x4_epi32(t, 2),
            _mm512_extracti32x4_epi32(t, 3),
        ),
    );
    finish(x, data, data.len() - left)
}

/// [`fold`] on the four lanes of an AVX-512 register.
#[cfg(all(target_arch = "x86_64", giong_avx512))]
#[inline]
#[allow(clippy::incompatible_msrv)] // Rust 1.89+ only (`giong_avx512`).
#[target_feature(enable = "avx512f,vpclmulqdq")]
unsafe fn fold512(a: __m512i, b: __m512i, keys: __m512i) -> __m512i {
    let t1 = _mm512_clmulepi64_epi128(a, keys, 0x00);
    let t2 = _mm512_clmulepi64_epi128(a, keys, 0x11);
    // b ^ t1 ^ t2 in one instruction.
    _mm512_ternarylogic_epi64(b, t1, t2, 0x96)
}

/// Byte-shuffle controls: `SHIFT[r..r + 16]` moves a block's first `r`
/// bytes to its top with zeros below, `SHIFT[16 + r..32 + r]` its last
/// 16 - r bytes to its bottom with zeros (top bit set) above.
#[cfg(target_arch = "x86_64")]
const SHIFT: [u8; 48] = {
    let mut t = [0x80u8; 48];
    let mut i = 0;
    while i < 16 {
        t[16 + i] = i as u8;
        i += 1;
    }
    t
};

/// `a` carried 16 or 64 bytes ahead (by `keys`), plus `b`.
#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "pclmulqdq,sse2")]
unsafe fn fold(a: __m128i, b: __m128i, keys: __m128i) -> __m128i {
    let t1 = _mm_clmulepi64_si128(a, keys, 0x00);
    let t2 = _mm_clmulepi64_si128(a, keys, 0x11);
    _mm_xor_si128(_mm_xor_si128(b, t1), t2)
}

/// Adler-32's sums after `data` with AVX2, 32 bytes at a time: the byte
/// sums by `vpsadbw`, the weighted sums for `b` (32 for the first byte of
/// a chunk down to 1 for the last) by `vpmaddubsw` and `vpmaddwd`, and the
/// sums of `a` before each chunk, which `b` gets 32 times. Reduced every
/// block of at most 5552 bytes, as the plain code is.
///
/// # Safety
///
/// The processor must have AVX2.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn adler32_avx2(mut a: u32, mut b: u32, data: &[u8]) -> (u32, u32) {
    const MOD: u64 = 65_521;
    // Whole chunks of 32 bytes per block: 173 of them.
    const BLOCK: usize = 5552 / 32 * 32;
    let zero = _mm256_setzero_si256();
    let ones = _mm256_set1_epi16(1);
    let weights = _mm256_set_epi8(
        1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
        26, 27, 28, 29, 30, 31, 32,
    );
    let sum = |v: __m256i| -> u64 {
        let mut lanes = [0u32; 8];
        // SAFETY: `lanes` is 32 writable bytes; the store is unaligned.
        _mm256_storeu_si256(lanes.as_mut_ptr().cast(), v);
        lanes.iter().map(|&x| u64::from(x)).sum()
    };
    let whole = data.len() / 32 * 32;
    for block in data[..whole].chunks(BLOCK) {
        let mut s1 = zero;
        let mut s2 = zero;
        let mut s1_before = zero;
        // Two chunks a round: `a` before the second is `a` before the
        // first plus the first's sum.
        let mut pairs = block.chunks_exact(64);
        for pair in &mut pairs {
            let pair: &[u8; 64] = pair.try_into().expect("64 bytes");
            // SAFETY: `pair` is 64 readable bytes; the loads are unaligned.
            let x0 = _mm256_loadu_si256(pair.as_ptr().cast());
            let x1 = _mm256_loadu_si256(pair[32..].as_ptr().cast());
            let d0 = _mm256_sad_epu8(x0, zero);
            let d1 = _mm256_sad_epu8(x1, zero);
            s1_before = _mm256_add_epi32(s1_before, _mm256_add_epi32(_mm256_slli_epi32(s1, 1), d0));
            s1 = _mm256_add_epi32(s1, _mm256_add_epi32(d0, d1));
            let w0 = _mm256_madd_epi16(_mm256_maddubs_epi16(x0, weights), ones);
            let w1 = _mm256_madd_epi16(_mm256_maddubs_epi16(x1, weights), ones);
            s2 = _mm256_add_epi32(s2, _mm256_add_epi32(w0, w1));
        }
        for chunk in pairs.remainder().chunks_exact(32) {
            let chunk: &[u8; 32] = chunk.try_into().expect("32 bytes");
            // SAFETY: `chunk` is 32 readable bytes; the load is unaligned.
            let x = _mm256_loadu_si256(chunk.as_ptr().cast());
            s1_before = _mm256_add_epi32(s1_before, s1);
            s1 = _mm256_add_epi32(s1, _mm256_sad_epu8(x, zero));
            let weighted = _mm256_maddubs_epi16(x, weights);
            s2 = _mm256_add_epi32(s2, _mm256_madd_epi16(weighted, ones));
        }
        let n = (block.len() / 32) as u64;
        let a64 = u64::from(a) + sum(s1);
        let b64 = u64::from(b) + 32 * n * u64::from(a) + 32 * sum(s1_before) + sum(s2);
        a = (a64 % MOD) as u32;
        b = (b64 % MOD) as u32;
    }
    for &x in &data[whole..] {
        a += u32::from(x);
        b += a;
    }
    (a % MOD as u32, b % MOD as u32)
}

/// Adler-32's sums after `data` with AVX512-VNNI, in chunks of 64 bytes,
/// four a round: the byte sums by `vpsadbw`, the weighted sums for `b`
/// (64 for the first byte of a chunk down to 1 for the last) by
/// `vpdpbusd`, and the sums of `a` before each chunk, which `b` gets 64
/// times. A block of 1024 chunks keeps every 32-bit lane below 2^31 (the
/// weighted sums reach 1024 * 4 * 255 * 64, about 2^26), and is reduced in
/// 64 bits.
///
/// # Safety
///
/// The processor must have AVX-512F, AVX-512BW and AVX512-VNNI.
#[cfg(all(target_arch = "x86_64", giong_avx512))]
#[allow(clippy::incompatible_msrv)] // Rust 1.89+ only (`giong_avx512`).
#[target_feature(enable = "avx512f,avx512bw,avx512vnni")]
unsafe fn adler32_vnni(mut a: u32, mut b: u32, data: &[u8]) -> (u32, u32) {
    const MOD: u64 = 65_521;
    const BLOCK: usize = 1024 * 64;
    const WEIGHTS: [i8; 64] = {
        let mut w = [0i8; 64];
        let mut i = 0;
        while i < 64 {
            w[i] = (64 - i) as i8;
            i += 1;
        }
        w
    };
    let zero = _mm512_setzero_si512();
    // SAFETY: `WEIGHTS` is 64 readable bytes; the load is unaligned.
    let weights = _mm512_loadu_si512(WEIGHTS.as_ptr().cast());
    // The byte sums sit in 64-bit lanes (from `vpsadbw`); the weighted
    // sums in 32-bit lanes, split into 64-bit ones first.
    let sum64 = |v: __m512i| -> u64 { _mm512_reduce_add_epi64(v) as u64 };
    let sum32 = |v: __m512i| -> u64 {
        let low = _mm512_and_si512(v, _mm512_set1_epi64(0xffff_ffff));
        sum64(_mm512_add_epi64(low, _mm512_srli_epi64(v, 32)))
    };
    // A load that crosses a cache line costs two, so the loads start at a
    // multiple of 64 bytes: the `head` bytes before it are a first chunk
    // of their own, read with the bytes after them masked off, and
    // weighted from `head` down to 1 (`HEAD[64 - head..]`).
    const HEAD: [i8; 128] = {
        let mut w = [0i8; 128];
        let mut i = 0;
        while i < 128 {
            w[i] = (64 - i as i32) as i8;
            i += 1;
        }
        w
    };
    let head = data.as_ptr().align_offset(64);
    let (mut s1_head, mut s2_head, mut n_head) = (zero, zero, 0);
    let data = if head != 0 && head < 64 && data.len() >= 256 + head {
        let w: &[i8; 64] = HEAD[64 - head..128 - head].try_into().expect("64 bytes");
        // SAFETY: `w` is 64 readable bytes; the load is unaligned. The
        // mask reads `data[..head]` only, which is in bounds.
        let (w, x) = (
            _mm512_loadu_si512(w.as_ptr().cast()),
            _mm512_maskz_loadu_epi8((1u64 << head) - 1, data.as_ptr().cast()),
        );
        s1_head = _mm512_sad_epu8(x, zero);
        s2_head = _mm512_dpbusd_epi32(zero, x, w);
        n_head = head as u64;
        &data[head..]
    } else {
        data
    };
    let whole = data.len() / 64 * 64;
    for block in data[..whole].chunks(BLOCK) {
        // `s1`: the byte sums so far. `b` gets, for each chunk, 64 times
        // the byte sums before it: per round of four chunks, 256 times
        // those before the round (`rounds`), plus 192, 128 and 64 times
        // the first three chunks' sums (`q3`, `q2`, `q1`); per chunk after
        // the rounds, 64 times those before it (`singles`).
        let mut s1 = s1_head;
        let mut rounds = zero;
        let (mut q3, mut q2, mut q1) = (zero, zero, zero);
        let mut singles = zero;
        // Four sums for `b`, so the multiply-adds do not wait on each
        // other.
        let (mut s2a, mut s2b, mut s2c, mut s2d) = (s2_head, zero, zero, zero);
        let mut quads = block.chunks_exact(256);
        for quad in &mut quads {
            let quad: &[u8; 256] = quad.try_into().expect("256 bytes");
            // SAFETY: `quad` is 256 readable bytes; the loads are
            // unaligned.
            let x0 = _mm512_loadu_si512(quad.as_ptr().cast());
            let x1 = _mm512_loadu_si512(quad[64..].as_ptr().cast());
            let x2 = _mm512_loadu_si512(quad[128..].as_ptr().cast());
            let x3 = _mm512_loadu_si512(quad[192..].as_ptr().cast());
            let d0 = _mm512_sad_epu8(x0, zero);
            let d1 = _mm512_sad_epu8(x1, zero);
            let d2 = _mm512_sad_epu8(x2, zero);
            let d3 = _mm512_sad_epu8(x3, zero);
            rounds = _mm512_add_epi32(rounds, s1);
            q3 = _mm512_add_epi32(q3, d0);
            q2 = _mm512_add_epi32(q2, d1);
            q1 = _mm512_add_epi32(q1, d2);
            s1 = _mm512_add_epi32(
                s1,
                _mm512_add_epi32(_mm512_add_epi32(d0, d1), _mm512_add_epi32(d2, d3)),
            );
            s2a = _mm512_dpbusd_epi32(s2a, x0, weights);
            s2b = _mm512_dpbusd_epi32(s2b, x1, weights);
            s2c = _mm512_dpbusd_epi32(s2c, x2, weights);
            s2d = _mm512_dpbusd_epi32(s2d, x3, weights);
        }
        for chunk in quads.remainder().chunks_exact(64) {
            let chunk: &[u8; 64] = chunk.try_into().expect("64 bytes");
            // SAFETY: `chunk` is 64 readable bytes; the load is unaligned.
            let x = _mm512_loadu_si512(chunk.as_ptr().cast());
            singles = _mm512_add_epi32(singles, s1);
            s1 = _mm512_add_epi32(s1, _mm512_sad_epu8(x, zero));
            s2a = _mm512_dpbusd_epi32(s2a, x, weights);
        }
        let n = block.len() as u64 + n_head;
        (s1_head, s2_head, n_head) = (zero, zero, 0);
        let a64 = u64::from(a) + sum64(s1);
        // 256 * rounds + 64 * (3 * q3 + 2 * q2 + q1 + singles), per lane.
        let thirds = _mm512_add_epi64(_mm512_slli_epi64(q3, 1), q3);
        let rest = _mm512_add_epi64(_mm512_slli_epi64(q2, 1), _mm512_add_epi64(q1, singles));
        let before = _mm512_add_epi64(
            _mm512_slli_epi64(rounds, 8),
            _mm512_slli_epi64(_mm512_add_epi64(thirds, rest), 6),
        );
        let s2 = _mm512_add_epi32(_mm512_add_epi32(s2a, s2b), _mm512_add_epi32(s2c, s2d));
        let b64 = u64::from(b) + n * u64::from(a) + sum64(before) + sum32(s2);
        a = (a64 % MOD) as u32;
        b = (b64 % MOD) as u32;
    }
    for &x in &data[whole..] {
        a += u32::from(x);
        b += a;
    }
    (a % MOD as u32, b % MOD as u32)
}
