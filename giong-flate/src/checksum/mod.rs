//! CRC-32 (gzip's) and Adler-32 (zlib's): table and lane code in safe
//! Rust, and on x86-64 the faster copies in `simd`, chosen at run time.

mod simd;

/// CRC-32 as gzip and zip use it (IEEE 802.3, reflected, polynomial
/// 0xEDB88320), computed eight bytes at a time.
///
/// ```
/// let mut crc = giong_flate::Crc32::new();
/// crc.update(b"123456789");
/// assert_eq!(crc.value(), 0xcbf4_3926);
/// ```
#[derive(Clone, Copy, Debug)]
pub struct Crc32(u32);

/// `TABLES[k][b]`: the CRC of byte `b` followed by `k` zero bytes.
const TABLES: [[u32; 256]; 8] = {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xedb8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut k = 1;
    while k < 8 {
        let mut i = 0;
        while i < 256 {
            let prev = t[k - 1][i];
            t[k][i] = (prev >> 8) ^ t[0][(prev & 0xff) as usize];
            i += 1;
        }
        k += 1;
    }
    t
};

impl Default for Crc32 {
    fn default() -> Self {
        Self::new()
    }
}

impl Crc32 {
    /// The CRC of no bytes.
    pub fn new() -> Self {
        Crc32(!0)
    }

    /// Adds `bytes`.
    pub fn update(&mut self, bytes: &[u8]) {
        self.0 = match simd::crc32(self.0, bytes) {
            Some(c) => c,
            None => crc32_tables(self.0, bytes),
        };
    }

    /// The CRC of the bytes added so far.
    pub fn value(&self) -> u32 {
        !self.0
    }
}

/// The CRC register `c` after `bytes`, eight bytes at a time by tables.
fn crc32_tables(mut c: u32, bytes: &[u8]) -> u32 {
    let mut chunks = bytes.chunks_exact(8);
    for w in &mut chunks {
        let lo = u32::from_le_bytes([w[0], w[1], w[2], w[3]]) ^ c;
        let hi = u32::from_le_bytes([w[4], w[5], w[6], w[7]]);
        c = TABLES[7][(lo & 0xff) as usize]
            ^ TABLES[6][((lo >> 8) & 0xff) as usize]
            ^ TABLES[5][((lo >> 16) & 0xff) as usize]
            ^ TABLES[4][(lo >> 24) as usize]
            ^ TABLES[3][(hi & 0xff) as usize]
            ^ TABLES[2][((hi >> 8) & 0xff) as usize]
            ^ TABLES[1][((hi >> 16) & 0xff) as usize]
            ^ TABLES[0][(hi >> 24) as usize];
    }
    for &b in chunks.remainder() {
        c = TABLES[0][((c ^ u32::from(b)) & 0xff) as usize] ^ (c >> 8);
    }
    c
}

/// The CRC-32 of `bytes`.
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut c = Crc32::new();
    c.update(bytes);
    c.value()
}

/// Adler-32 as zlib uses it (RFC 1950).
///
/// ```
/// let mut a = giong_flate::Adler32::new();
/// a.update(b"Wikipedia");
/// assert_eq!(a.value(), 0x11e6_0398);
/// ```
#[derive(Clone, Copy, Debug)]
pub struct Adler32 {
    a: u32,
    b: u32,
}

impl Default for Adler32 {
    fn default() -> Self {
        Self::new()
    }
}

/// The most bytes whose sums fit in 32 bits before they are reduced.
const NMAX: usize = 5552;
const MOD: u32 = 65521;

impl Adler32 {
    /// The checksum of no bytes.
    pub fn new() -> Self {
        Adler32 { a: 1, b: 0 }
    }

    /// Adds `bytes`.
    pub fn update(&mut self, bytes: &[u8]) {
        (self.a, self.b) = match simd::adler32(self.a, self.b, bytes) {
            Some(ab) => ab,
            None => adler_lanes(self.a, self.b, bytes),
        };
    }

    /// The checksum of the bytes added so far.
    pub fn value(&self) -> u32 {
        self.b << 16 | self.a
    }
}

/// Bytes summed in each lane before the sums are folded in.
const LANES: usize = 32;

/// Adler-32's sums `a` and `b` after `bytes`, with `LANES` independent
/// sums the compiler turns into vector additions: lane `j` sums the bytes
/// at positions `j` mod 32 (`la`) and those sums as they grow (`lb`). For a
/// block of `n` chunks of 32 bytes, `b` grows by `32 * n * a` plus
/// `sum over j of (32 * lb[j] - j * la[j])`.
#[inline(always)]
fn adler_lanes(mut a: u32, mut b: u32, bytes: &[u8]) -> (u32, u32) {
    // 5552 / 32 chunks keep every sum in 32 bits.
    const BLOCK: usize = NMAX / LANES * LANES;
    let mut blocks = bytes.chunks_exact(BLOCK);
    let run = |block: &[u8], a: &mut u32, b: &mut u32| {
        let mut la = [0u32; LANES];
        let mut lb = [0u32; LANES];
        let mut chunks = block.chunks_exact(LANES);
        let n = chunks.len() as u64;
        for chunk in &mut chunks {
            let chunk: &[u8; LANES] = chunk.try_into().expect("LANES bytes");
            for j in 0..LANES {
                lb[j] += la[j];
                la[j] += u32::from(chunk[j]);
            }
        }
        // lb[j] counts each chunk's byte once for every later chunk; add
        // the chunk itself.
        let (mut sa, mut sb) = (0u64, 0u64);
        for j in 0..LANES {
            sa += u64::from(la[j]);
            sb += (LANES as u64) * u64::from(lb[j] + la[j]) - j as u64 * u64::from(la[j]);
        }
        let b64 = u64::from(*b) + (LANES as u64) * n * u64::from(*a) + sb;
        let a64 = u64::from(*a) + sa;
        // The rest, under 32 bytes, one at a time.
        let (mut a2, mut b2) = ((a64 % u64::from(MOD)) as u32, (b64 % u64::from(MOD)) as u32);
        for &x in chunks.remainder() {
            a2 += u32::from(x);
            b2 += a2;
        }
        *a = a2 % MOD;
        *b = b2 % MOD;
    };
    for block in &mut blocks {
        run(block, &mut a, &mut b);
    }
    run(blocks.remainder(), &mut a, &mut b);
    (a, b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_the_bitwise_definition_at_every_length_and_split() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 7 + i / 13) as u8).collect();
        let bitwise = |d: &[u8]| {
            let mut c = !0u32;
            for &b in d {
                c ^= u32::from(b);
                for _ in 0..8 {
                    c = if c & 1 != 0 {
                        0xedb8_8320 ^ (c >> 1)
                    } else {
                        c >> 1
                    };
                }
            }
            !c
        };
        for n in [0, 1, 7, 8, 9, 15, 16, 17, 100, 1000] {
            assert_eq!(crc32(&data[..n]), bitwise(&data[..n]), "{n}");
            let mut c = Crc32::new();
            c.update(&data[..n / 3]);
            c.update(&data[n / 3..n]);
            assert_eq!(c.value(), bitwise(&data[..n]), "{n} split");
        }
    }

    #[test]
    fn adler32_reduces_on_long_input() {
        let data = vec![0xffu8; 100_000];
        let mut a = Adler32::new();
        a.update(&data);
        let (mut x, mut y) = (1u64, 0u64);
        for &b in &data {
            x = (x + u64::from(b)) % 65521;
            y = (y + x) % 65521;
        }
        assert_eq!(a.value(), (y << 16 | x) as u32);
    }

    /// Bytes from a small generator (xorshift), every value likely.
    fn noise(n: usize) -> Vec<u8> {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 24) as u8
            })
            .collect()
    }

    /// The vector copies (where this processor runs them) give what the
    /// tables give, at every length around their block sizes, from starts
    /// on and off a 64-byte line (the aligned head of the AVX-512 code in
    /// each of its cases), from every starting register, and in pieces.
    #[test]
    fn vector_checksums_match_the_tables() {
        let data = noise(140_000);
        let mut lens: Vec<usize> = (0..300).collect();
        lens.extend([
            511, 512, 513, 1023, 1024, 2047, 2048, 2049, 5551, 5552, 5553,
        ]);
        if !cfg!(miri) {
            // Past the AVX512-VNNI code's 64 KiB blocks; too slow for Miri.
            lens.extend([
                11_104, 20_000, 65_535, 65_536, 65_537, 131_072, 131_200, 139_990,
            ]);
        }
        let starts: &[usize] = if cfg!(miri) {
            &[0, 7, 60]
        } else {
            &[0, 1, 7, 15, 48, 60]
        };
        for &n in &lens {
            for &start in starts {
                if start + n > data.len() {
                    continue;
                }
                let d = &data[start..start + n];
                for c0 in [!0u32, 0, 0x1234_5678] {
                    let want = crc32_tables(c0, d);
                    let got = simd::crc32(c0, d).unwrap_or(want);
                    assert_eq!(got, want, "crc32 len {n} start {start} c0 {c0:x}");
                }
                for (a0, b0) in [(1u32, 0u32), (65_520, 65_520), (12_345, 54_321)] {
                    let (mut a, mut b) = (a0, b0);
                    for &x in d {
                        a = (a + u32::from(x)) % MOD;
                        b = (b + a) % MOD;
                    }
                    assert_eq!(adler_lanes(a0, b0, d), (a, b), "adler lanes len {n}");
                    let got = simd::adler32(a0, b0, d).unwrap_or((a, b));
                    assert_eq!(got, (a, b), "adler32 len {n} start {start}");
                }
            }
        }
        // In pieces of uneven sizes, through the public types.
        let mut c = Crc32::new();
        let mut a = Adler32::new();
        let mut at = 0;
        for k in 0.. {
            let n = (k * 37 + 1) % 700;
            let end = (at + n).min(data.len());
            c.update(&data[at..end]);
            a.update(&data[at..end]);
            at = end;
            if at == data.len() {
                break;
            }
        }
        assert_eq!(c.value(), !crc32_tables(!0, &data));
        let mut whole = Adler32::new();
        whole.update(&data);
        assert_eq!(a.value(), whole.value());
        let (x, y) = adler_lanes(1, 0, &data);
        assert_eq!(whole.value(), y << 16 | x);
    }

    /// Sums at their largest: 0xff bytes for many blocks of every copy,
    /// from sums just below the modulus.
    #[test]
    fn adler32_lanes_hold_the_largest_sums() {
        // Past two of the AVX512-VNNI code's 64 KiB blocks (one under
        // Miri, which is slow).
        let blocks = if cfg!(miri) { 1 } else { 2 };
        let data = vec![0xffu8; blocks * 65_536 + 3 * NMAX + 77];
        let (mut a, mut b) = (65_520u32, 65_520u32);
        for &x in &data {
            a = (a + u32::from(x)) % MOD;
            b = (b + a) % MOD;
        }
        assert_eq!(adler_lanes(65_520, 65_520, &data), (a, b));
        assert_eq!(
            simd::adler32(65_520, 65_520, &data).unwrap_or((a, b)),
            (a, b)
        );
    }
}
