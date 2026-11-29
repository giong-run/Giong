//! Gióng's HTTP/2 frame code (giong-http/src/h2/frame.rs, compiled here as
//! it is) against the parsers and serializers Vest 0.2.4 generates from
//! verify/h2_frame.vest (verify/h2_frame_vest.rs): the same answers first,
//! then nanoseconds per item, the best of 30 runs of 50 x 4,096 items.
//! See bench/vest-frames.sh and docs/verus.md.
#![allow(dead_code, unused_imports)]

#[path = "../../../giong-http/src/h2/frame.rs"]
mod frame;
#[path = "../../../verify/h2_frame_vest.rs"]
mod vest;

use frame::Head;
use vest::*;
use frame as hand;
use std::hint::black_box;
use std::time::Instant;
use vest_lib::prelude::*;

const N: usize = 4096;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn time<F: FnMut() -> u64>(name: &str, items: usize, mut f: F) -> f64 {
    let mut best = f64::MAX;
    for _ in 0..30 {
        let t = Instant::now();
        let mut acc = 0u64;
        for _ in 0..50 {
            acc = acc.wrapping_add(f());
        }
        black_box(acc);
        let ns = t.elapsed().as_nanos() as f64 / (50 * items) as f64;
        best = best.min(ns);
    }
    println!("{name:<28} {best:7.3} ns/item");
    best
}

#[inline(never)]
fn hand_heads(buf: &[u8]) -> u64 {
    let mut acc = 0u64;
    let mut at = 0;
    while let Some(head) = buf.get(at..at + 9).map(Head::parse) {
        acc = acc.wrapping_add(head.len as u64 ^ head.kind as u64 ^ head.flags as u64 ^ head.stream as u64);
        at += 9;
    }
    acc
}

#[inline(never)]
fn vest_heads(buf: &[u8]) -> u64 {
    let mut acc = 0u64;
    let mut at = 0;
    while let Ok((n, h)) = FrameHeaderFmt.parse(&&buf[at..]) {
        let head = Head { len: h.length as usize, kind: h.kind, flags: h.flags, stream: h.stream & 0x7fff_ffff };
        acc = acc.wrapping_add(head.len as u64 ^ head.kind as u64 ^ head.flags as u64 ^ head.stream as u64);
        at += n;
    }
    acc
}

#[inline(never)]
fn hand_settings(buf: &[u8]) -> u64 {
    let mut acc = 0u64;
    for s in buf.chunks_exact(6) {
        let id = u16::from_be_bytes([s[0], s[1]]);
        let value = hand::read_u32(&s[2..]);
        acc = acc.wrapping_add(id as u64 ^ value as u64);
    }
    acc
}

#[inline(never)]
fn vest_settings(buf: &[u8]) -> u64 {
    let mut acc = 0u64;
    for s in buf.chunks_exact(6) {
        let (_, v) = SettingFmt.parse(&s).unwrap();
        acc = acc.wrapping_add(v.identifier as u64 ^ v.value as u64);
    }
    acc
}

#[inline(never)]
fn hand_wu(bufs: &[[u8; 4]]) -> u64 {
    bufs.iter().map(|p| (hand::read_u32(p) & 0x7fff_ffff) as u64).fold(0, u64::wrapping_add)
}
#[inline(never)]
fn vest_wu(bufs: &[[u8; 4]]) -> u64 {
    bufs.iter()
        .map(|p| (WindowUpdateFmt.parse(&&p[..]).unwrap().1.increment & 0x7fff_ffff) as u64)
        .fold(0, u64::wrapping_add)
}
#[inline(never)]
fn hand_goaway(bufs: &[[u8; 8]]) -> u64 {
    bufs.iter()
        .map(|p| ((hand::read_u32(p) & 0x7fff_ffff) as u64) ^ hand::read_u32(&p[4..]) as u64)
        .fold(0, u64::wrapping_add)
}
#[inline(never)]
fn vest_goaway(bufs: &[[u8; 8]]) -> u64 {
    bufs.iter()
        .map(|p| {
            let g = GoawayFmt.parse(&&p[..]).unwrap().1;
            ((g.last_stream & 0x7fff_ffff) as u64) ^ g.code as u64
        })
        .fold(0, u64::wrapping_add)
}
#[inline(never)]
fn hand_priority(bufs: &[[u8; 5]]) -> u64 {
    bufs.iter().map(|p| hand::dependency(p) as u64).fold(0, u64::wrapping_add)
}
#[inline(never)]
fn vest_priority(bufs: &[[u8; 5]]) -> u64 {
    bufs.iter()
        .map(|p| (PriorityFmt.parse(&&p[..]).unwrap().1.dependency & 0x7fff_ffff) as u64)
        .fold(0, u64::wrapping_add)
}

#[inline(never)]
fn hand_write(heads: &[Head], out: &mut Vec<u8>) -> u64 {
    out.clear();
    for h in heads {
        hand::write_head(out, h.len, h.kind, h.flags, h.stream);
    }
    out.len() as u64 ^ out[out.len() - 1] as u64
}
#[inline(never)]
fn vest_write(heads: &[Head], out: &mut Vec<u8>) -> u64 {
    out.clear();
    for h in heads {
        let v = FrameHeader {
            length: h.len as u32,
            kind: h.kind,
            flags: h.flags,
            stream: h.stream & 0x7fff_ffff,
        };
        FrameHeaderFmt.serialize_into(&v, out);
    }
    out.len() as u64 ^ out[out.len() - 1] as u64
}

fn main() {
    let mut rng = Rng(0x9e3779b97f4a7c15);
    let mut buf = Vec::with_capacity(N * 9);
    let mut heads = Vec::new();
    for _ in 0..N {
        let r = rng.next();
        let b = r.to_le_bytes();
        let h = [b[0] & 0x3f, b[1], b[2], (b[3] % 10), b[4], b[5], b[6], b[7], (r >> 9) as u8];
        buf.extend_from_slice(&h);
        heads.push(Head::parse(&h));
    }
    let settings: Vec<u8> = (0..N * 6).map(|_| rng.next() as u8).collect();
    let wu: Vec<[u8; 4]> = (0..N).map(|_| (rng.next() as u32).to_be_bytes()).collect();
    let ga: Vec<[u8; 8]> = (0..N).map(|_| rng.next().to_be_bytes()).collect();
    let pr: Vec<[u8; 5]> = (0..N).map(|_| { let b = rng.next().to_be_bytes(); [b[0], b[1], b[2], b[3], b[4]] }).collect();

    // Same answers first.
    assert_eq!(hand_heads(&buf), vest_heads(&buf));
    assert_eq!(hand_settings(&settings), vest_settings(&settings));
    assert_eq!(hand_wu(&wu), vest_wu(&wu));
    assert_eq!(hand_goaway(&ga), vest_goaway(&ga));
    assert_eq!(hand_priority(&pr), vest_priority(&pr));
    let (mut o1, mut o2) = (Vec::with_capacity(N * 9), Vec::with_capacity(N * 9));
    hand_write(&heads, &mut o1);
    vest_write(&heads, &mut o2);
    assert_eq!(o1, o2);
    assert_eq!(o1, buf.iter().enumerate().map(|(i, &b)| if i % 9 == 5 { b & 0x7f } else { b }).collect::<Vec<_>>());

    let which = std::env::args().nth(1).unwrap_or_default();
    let run = |name: &str| which.is_empty() || name.starts_with(which.as_str());
    if run("head") {
        time("head parse  hand", N, || hand_heads(black_box(&buf)));
        time("head parse  vest", N, || vest_heads(black_box(&buf)));
    }
    if run("write") {
        time("head write  hand", N, || hand_write(black_box(&heads), &mut o1));
        time("head write  vest", N, || vest_write(black_box(&heads), &mut o2));
    }
    if run("settings") {
        time("setting     hand", N, || hand_settings(black_box(&settings)));
        time("setting     vest", N, || vest_settings(black_box(&settings)));
    }
    if run("wu") {
        time("window_upd  hand", N, || hand_wu(black_box(&wu)));
        time("window_upd  vest", N, || vest_wu(black_box(&wu)));
    }
    if run("goaway") {
        time("goaway      hand", N, || hand_goaway(black_box(&ga)));
        time("goaway      vest", N, || vest_goaway(black_box(&ga)));
    }
    if run("priority") {
        time("priority    hand", N, || hand_priority(black_box(&pr)));
        time("priority    vest", N, || vest_priority(black_box(&pr)));
    }
}
