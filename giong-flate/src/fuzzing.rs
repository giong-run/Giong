//! Entry points for the fuzz targets in `giong-flate/fuzz`.

/// Arbitrary bytes decoded as raw deflate, zlib and gzip, in one piece
/// and in small pieces: never panics, never writes past the limit, and
/// in pieces gives what it gives whole. Gives the raw deflate result, for
/// the fuzz target to compare with another decoder.
pub fn decode(data: &[u8]) -> Option<Vec<u8>> {
    let limit = 1 << 20;
    let whole = crate::inflate(data, limit);
    if let Ok(out) = &whole {
        assert!(out.len() <= limit);
        // Three bytes more of input at a time, seven bytes of room: the
        // same bytes. Input not taken is passed again with the next.
        let mut d = crate::Inflate::new();
        let mut got = Vec::new();
        let mut buf = [0u8; 7];
        let (mut read, mut have) = (0, 0);
        while !d.is_done() {
            have = (have + 3).min(data.len());
            let step = d
                .decompress(&data[read..have], &mut buf)
                .expect("the whole stream decoded");
            got.extend_from_slice(&buf[..step.written]);
            read += step.read;
            assert!(
                step.read > 0 || step.written > 0 || have < data.len() || d.is_done(),
                "no progress"
            );
        }
        assert_eq!(read, data.len(), "the stream ends elsewhere in pieces");
        assert_eq!(&got, out);
    }
    if let Ok(out) = crate::zlib::decompress(data, limit) {
        assert!(out.len() <= limit);
    }
    if let Ok(out) = crate::gzip::decompress(data, limit) {
        assert!(out.len() <= limit);
    }
    whole.ok()
}

/// Arbitrary bytes compressed at the level of the first byte, in pieces
/// cut by the second, then decompressed: the round trip gives them back.
/// The same compressor reset compresses them again as a new one does.
/// Gives the stream, for the fuzz target to decode with another decoder.
pub fn round_trip(data: &[u8]) -> Vec<u8> {
    let [level, cut, data @ ..] = data else {
        return Vec::new();
    };
    let level = level % 10;
    let cut = usize::from(*cut).max(1) * 97;
    let mut c = crate::Deflate::new(level);
    let mut packed = Vec::new();
    let mut chunks = data.chunks(cut).peekable();
    if chunks.peek().is_none() {
        c.compress(&[], true, &mut packed);
    }
    while let Some(chunk) = chunks.next() {
        c.compress(chunk, chunks.peek().is_none(), &mut packed);
    }
    let whole = crate::deflate(data, level);
    assert_eq!(whole, packed, "pieces and whole differ");
    c.reset();
    let mut again = Vec::new();
    c.compress(data, true, &mut again);
    assert_eq!(whole, again, "a reset compressor and a new one differ");
    let back = crate::inflate(&packed, data.len()).expect("our own stream decodes");
    assert_eq!(back, data);
    packed
}

#[cfg(test)]
mod tests {
    /// The fuzz targets' seeds pass the targets' checks, and the raw
    /// deflate ones decode.
    #[test]
    fn seeds_pass() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/fuzz/seeds");
        // Absent where only the test binaries are copied (the kernel VMs).
        if !std::path::Path::new(dir).exists() {
            return;
        }
        for entry in std::fs::read_dir(format!("{dir}/decode")).unwrap() {
            let path = entry.unwrap().path();
            let raw = !path.ends_with("zlib") && !path.ends_with("gzip");
            let decoded = super::decode(&std::fs::read(&path).unwrap());
            assert_eq!(decoded.is_some(), raw, "{}", path.display());
        }
        for entry in std::fs::read_dir(format!("{dir}/round_trip")).unwrap() {
            super::round_trip(&std::fs::read(entry.unwrap().path()).unwrap());
        }
    }
}
