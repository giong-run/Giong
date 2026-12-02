//! Arbitrary bytes as deflate, zlib and gzip: no panic, the limit holds,
//! pieces decode as the whole does, and miniz_oxide agrees with every
//! raw deflate stream giong-flate accepts.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    if let Some(ours) = giong_flate::fuzzing::decode(data) {
        let theirs = miniz_oxide::inflate::decompress_to_vec_with_limit(data, 1 << 20)
            .expect("miniz_oxide refuses a stream giong-flate accepts");
        assert_eq!(ours, theirs, "the decoders disagree");
    }
});
