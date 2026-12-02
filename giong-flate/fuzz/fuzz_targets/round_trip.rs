//! Arbitrary bytes compressed at every level, whole and in pieces: the
//! same stream either way, and both giong-flate and miniz_oxide give the
//! bytes back.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    // The level and the size of the pieces come first.
    if data.len() < 2 {
        return;
    }
    let packed = giong_flate::fuzzing::round_trip(data);
    let theirs =
        miniz_oxide::inflate::decompress_to_vec(&packed).expect("miniz_oxide reads the stream");
    assert_eq!(&theirs[..], &data[2..]);
});
