//! giong-flate against miniz_oxide, both ways, on data of many shapes.

use giong_flate::{gzip, zlib, Deflate, ErrorKind, Inflate};

/// A small deterministic generator (xorshift).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// Inputs: empty, tiny, runs, text-like, random, mixed, and long.
fn inputs() -> Vec<Vec<u8>> {
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    let words = [
        &b"the "[..],
        b"quick ",
        b"brown ",
        b"fox ",
        b"jumps ",
        b"over ",
        b"lazy ",
        b"dog\n",
        b"{\"id\": ",
        b"}, ",
    ];
    let text = |r: &mut Rng, n: usize| {
        let mut v = Vec::new();
        while v.len() < n {
            v.extend_from_slice(words[(r.next() % words.len() as u64) as usize]);
        }
        v.truncate(n);
        v
    };
    let random = |r: &mut Rng, n: usize| (0..n).map(|_| r.next() as u8).collect::<Vec<u8>>();
    let mut v = vec![
        vec![],
        b"a".to_vec(),
        b"ab".to_vec(),
        b"abc".to_vec(),
        vec![0; 1],
        vec![0; 258],
        vec![0; 259],
        vec![7; 100_000],
        (0..=255u8).cycle().take(70_000).collect(),
    ];
    for n in [
        10, 100, 1000, 32_767, 32_768, 32_769, 65_536, 200_000, 1_000_000,
    ] {
        v.push(text(&mut r, n));
        v.push(random(&mut r, n.min(200_000)));
    }
    // Text with random runs inside, and a period just over the window.
    let mut mixed = text(&mut r, 300_000);
    for i in (0..mixed.len()).step_by(5000) {
        let end = (i + 300).min(mixed.len());
        let noise = random(&mut r, end - i);
        mixed[i..end].copy_from_slice(&noise);
    }
    v.push(mixed);
    // Coded blocks and stored ones in turn: the decoder leaves its fast
    // loop for a stored block, whose bytes it copies past the bit buffer.
    let mut turns = Vec::new();
    for _ in 0..3 {
        turns.extend(text(&mut r, 40_000));
        turns.extend(random(&mut r, 70_000));
    }
    v.push(turns);
    // Rare literals (long codes) right before rare long matches far back
    // (long codes and the most extra bits), among common short ones: the
    // most bits a few symbols in a row can take.
    let mut far = text(&mut r, 40_000);
    while far.len() < 400_000 {
        if r.next() % 40 == 0 {
            far.push(r.next() as u8);
            far.push(r.next() as u8);
            let from = far.len() - 24_577 - (r.next() % 8000) as usize;
            let n = 227 + (r.next() % 30) as usize;
            far.extend_from_within(from..from + n);
        } else {
            far.push(b'a' + (r.next() % 4) as u8);
            let from = far.len() - 1 - (r.next() % 100) as usize;
            for k in 0..3 + (r.next() % 8) as usize {
                far.push(far[from + k]);
            }
        }
    }
    v.push(far);
    let unit = random(&mut r, 33_000);
    v.push(unit.repeat(5));
    v
}

#[test]
fn every_level_round_trips_and_miniz_reads_it() {
    for data in inputs() {
        for level in 0..=9 {
            let packed = giong_flate::deflate(&data, level);
            let theirs = miniz_oxide::inflate::decompress_to_vec(&packed).unwrap_or_else(|e| {
                panic!("miniz refuses level {level}, {} bytes: {e:?}", data.len())
            });
            assert!(
                theirs == data,
                "miniz reads other bytes: level {level}, {} bytes: {:?} -> {:02x?} -> {:?}",
                data.len(),
                String::from_utf8_lossy(&data[..data.len().min(64)]),
                &packed[..packed.len().min(64)],
                String::from_utf8_lossy(&theirs[..theirs.len().min(64)])
            );
            let ours = giong_flate::inflate(&packed, data.len()).unwrap();
            assert!(ours == data, "level {level}, {} bytes", data.len());
        }
    }
}

#[test]
fn what_miniz_writes_is_read_the_same() {
    for data in inputs() {
        for level in [0, 1, 2, 6, 9, 10] {
            let packed = miniz_oxide::deflate::compress_to_vec(&data, level);
            let ours = giong_flate::inflate(&packed, data.len()).unwrap();
            assert!(ours == data, "level {level}, {} bytes", data.len());
            let z = miniz_oxide::deflate::compress_to_vec_zlib(&data, level);
            assert!(zlib::decompress(&z, data.len()).unwrap() == data);
        }
    }
}

#[test]
fn pieces_of_every_size_decode_the_same() {
    let data = inputs().swap_remove(14);
    let packed = giong_flate::deflate(&data, 6);
    for (in_step, out_step) in [
        (1, 1),
        (1, 7),
        (3, 300),
        (64, 1),
        (1000, 65_536),
        (7, 32_768),
    ] {
        // Input arrives `in_step` bytes at a time; what a call leaves is
        // passed again with the next piece.
        let mut d = Inflate::new();
        let mut got = Vec::new();
        let mut buf = vec![0u8; out_step];
        let mut arrived = 0;
        let mut at = 0;
        while !d.is_done() {
            let step = d.decompress(&packed[at..arrived], &mut buf).unwrap();
            got.extend_from_slice(&buf[..step.written]);
            at += step.read;
            if step.read == 0 && step.written == 0 {
                assert!(
                    arrived < packed.len(),
                    "stuck at {} of {}",
                    got.len(),
                    data.len()
                );
                arrived = (arrived + in_step).min(packed.len());
            }
        }
        assert_eq!(at, packed.len());
        assert!(got == data, "pieces {in_step}/{out_step}");
    }
}

#[test]
fn compressing_in_pieces_gives_the_same_stream() {
    let data = inputs().swap_remove(16);
    for level in [0, 1, 4, 6, 9] {
        let whole = giong_flate::deflate(&data, level);
        for cut in [1, 1000, 65_536, 100_000] {
            let mut c = Deflate::new(level);
            let mut out = Vec::new();
            let mut chunks = data.chunks(cut).peekable();
            while let Some(chunk) = chunks.next() {
                c.compress(chunk, chunks.peek().is_none(), &mut out);
            }
            assert!(out == whole, "level {level}, pieces of {cut}");
        }
    }
}

#[test]
fn gzip_members_join_and_miniz_gzip_bodies_decode() {
    let a = gzip::compress(b"first ", 6);
    let b = gzip::compress(b"second", 1);
    let both = [a.clone(), b].concat();
    assert_eq!(gzip::decompress(&both, 100).unwrap(), b"first second");
    // Every split of the joined members.
    for cut in 0..both.len() {
        let mut d = gzip::Decoder::new();
        let mut out = [0u8; 32];
        let s1 = d.decompress(&both[..cut], &mut out).unwrap();
        let s2 = d
            .decompress(&both[s1.read..], &mut out[s1.written..])
            .unwrap();
        assert_eq!(s1.read + s2.read, both.len());
        assert_eq!(&out[..s1.written + s2.written], b"first second");
        d.finish().unwrap();
    }
    // Truncated or changed data is refused.
    let cut = gzip::decompress(&a[..a.len() - 1], 100).unwrap_err();
    assert_eq!(cut.kind(), ErrorKind::Truncated);
    let mut bad = a.clone();
    let n = bad.len();
    bad[n - 6] ^= 1;
    assert_eq!(
        gzip::decompress(&bad, 100).unwrap_err().kind(),
        ErrorKind::Checksum
    );
}

#[test]
fn limits_refuse_bombs() {
    let bomb = giong_flate::deflate(&vec![0u8; 10_000_000], 9);
    assert!(bomb.len() < 20_000);
    let err = giong_flate::inflate(&bomb, 1 << 20).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::TooLarge);
    assert!(err.to_string().starts_with("GIONG-E4203"), "{err}");
    assert_eq!(
        giong_flate::inflate(&bomb, 10_000_000).unwrap().len(),
        10_000_000
    );
    let gz = gzip::compress(&vec![1u8; 100_000], 6);
    assert_eq!(
        gzip::decompress(&gz, 99_999).unwrap_err().kind(),
        ErrorKind::TooLarge
    );
    assert_eq!(gzip::decompress(&gz, 100_000).unwrap().len(), 100_000);
}

#[test]
fn damaged_streams_are_refused_not_panicked_on() {
    let data = inputs().swap_remove(12);
    let packed = giong_flate::deflate(&data, 6);
    let mut r = Rng(7);
    for _ in 0..2000 {
        let mut bad = packed.clone();
        for _ in 0..1 + r.next() % 4 {
            let i = (r.next() % bad.len() as u64) as usize;
            bad[i] ^= 1 << (r.next() % 8);
        }
        let ours = giong_flate::inflate(&bad, 1 << 22);
        let theirs = miniz_oxide::inflate::decompress_to_vec_with_limit(&bad, 1 << 22);
        if let (Ok(o), Ok(t)) = (&ours, &theirs) {
            assert!(o == t, "both accept, outputs differ");
        }
        if let (Ok(_), Err(e)) = (&ours, &theirs) {
            panic!("we accept what miniz refuses: {e:?}");
        }
    }
    // A stream cut anywhere ends early.
    for cut in [0, 1, packed.len() / 2, packed.len() - 1] {
        let err = giong_flate::inflate(&packed[..cut], 1 << 22).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Truncated, "cut at {cut}");
    }
    let mut trailing = packed.clone();
    trailing.push(0);
    assert_eq!(
        giong_flate::inflate(&trailing, 1 << 22).unwrap_err().kind(),
        ErrorKind::TrailingData
    );
}

/// Splits `data` into messages of varied sizes, as permessage-deflate sees
/// them.
fn messages(data: &[u8], seed: u64) -> Vec<&[u8]> {
    let mut r = Rng(seed | 1);
    let mut out = Vec::new();
    let mut at = 0;
    while at < data.len() {
        let n = match r.next() % 4 {
            0 => 1 + (r.next() % 16) as usize,
            1 => 1 + (r.next() % 2000) as usize,
            2 => 1 + (r.next() % 40_000) as usize,
            _ => 1 + (r.next() % 150_000) as usize,
        };
        let n = n.min(data.len() - at);
        out.push(&data[at..at + n]);
        at += n;
    }
    out
}

/// Inflates `input` (a whole stream so far, possibly sync-flushed) into a
/// vector with `d`, which keeps its window across calls.
fn inflate_some(d: &mut Inflate, mut input: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut chunk = vec![0u8; 7_000];
    loop {
        let step = d.decompress(input, &mut chunk).expect("valid stream");
        out.extend_from_slice(&chunk[..step.written]);
        input = &input[step.read..];
        if input.is_empty() && step.written < chunk.len() {
            return out;
        }
    }
}

#[test]
fn sync_flushes_end_messages_that_decode_one_by_one() {
    for level in 0..=9u8 {
        for (i, data) in inputs().iter().enumerate() {
            let mut c = Deflate::new(level);
            let mut ours = Inflate::new();
            let mut theirs =
                miniz_oxide::inflate::stream::InflateState::new(miniz_oxide::DataFormat::Raw);
            for (m, msg) in messages(data, i as u64 * 31 + u64::from(level))
                .iter()
                .enumerate()
            {
                let mut out = Vec::new();
                c.compress(msg, false, &mut out);
                c.flush(&mut out);
                assert!(
                    out.ends_with(&[0, 0, 0xff, 0xff]),
                    "level {level} input {i} message {m}"
                );
                // As permessage-deflate: the last four bytes left off on
                // the wire, put back before decoding.
                let wire = &out[..out.len() - 4];
                let mut input = wire.to_vec();
                input.extend_from_slice(&[0, 0, 0xff, 0xff]);
                assert_eq!(
                    inflate_some(&mut ours, &input),
                    *msg,
                    "level {level} input {i} message {m}"
                );
                let mut buf = vec![0u8; msg.len() + 64];
                let res = miniz_oxide::inflate::stream::inflate(
                    &mut theirs,
                    &input,
                    &mut buf,
                    miniz_oxide::MZFlush::Sync,
                );
                assert_eq!(
                    &buf[..res.bytes_written],
                    *msg,
                    "miniz, level {level} input {i} message {m}"
                );
            }
        }
    }
}

#[test]
fn a_flush_with_nothing_new_is_an_empty_stored_block() {
    let mut c = Deflate::new(6);
    let mut out = Vec::new();
    c.flush(&mut out);
    assert_eq!(out, [0, 0, 0, 0xff, 0xff]);
    out.clear();
    c.compress(b"abcabcabc", false, &mut out);
    c.flush(&mut out);
    let len = out.len();
    c.flush(&mut out);
    // From a byte boundary: the block header takes a byte of its own.
    assert_eq!(out[len..], [0, 0, 0, 0xff, 0xff]);
    c.compress(b"abc", true, &mut out);
    assert_eq!(giong_flate::inflate(&out, 100).unwrap(), b"abcabcabcabc");
}
