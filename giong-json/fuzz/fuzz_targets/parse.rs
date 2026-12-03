//! Arbitrary bytes as JSON: no panic; what giong-json accepts writes and
//! reads back as the same value; and serde_json judges the input alike,
//! except where giong-json differs by design (a repeated key is refused, a
//! number past f64's range is kept as written).
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let ours = giong_json::fuzzing::round_trip(data);
    let theirs = serde_json::from_slice::<serde_json::Value>(data);
    match (ours, theirs) {
        (Some(_), Err(e)) => assert!(
            e.to_string().starts_with("number out of range"),
            "giong-json accepts what serde_json refuses: {e}"
        ),
        (None, Ok(_)) => {
            let err = giong_json::parse_bytes(data).unwrap_err();
            assert_eq!(
                err.kind(),
                giong_json::ErrorKind::DuplicateKey,
                "giong-json refuses what serde_json accepts: {err}"
            );
        }
        _ => {}
    }
});
