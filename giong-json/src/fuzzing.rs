//! What the fuzz targets run, also run on their seeds by the tests.

use crate::Value;

/// Parses `data`; when it is JSON, checks that writing the value (compact
/// and indented) and reading it back gives the same value, and that the
/// compact text is stable. Returns the value.
pub fn round_trip(data: &[u8]) -> Option<Value> {
    let v = crate::parse_bytes(data).ok()?;
    let compact = crate::to_string(&v);
    assert_eq!(compact.len(), v.compact_len(), "compact_len");
    let back = crate::parse(&compact).expect("our compact output parses");
    assert!(
        back == v,
        "compact output reads back as another value: {compact}"
    );
    assert_eq!(crate::to_string(&back), compact, "compact output is stable");
    let pretty = crate::to_string_pretty(&v);
    let back = crate::parse(&pretty).expect("our indented output parses");
    assert!(
        back == v,
        "indented output reads back as another value: {pretty}"
    );
    Some(v)
}

/// Reads `data` through serde as a [`Value`] and as `IgnoredAny`, and
/// checks both judge it as [`parse_bytes`](crate::parse_bytes) does: the
/// same value (numbers that are not 64-bit integers compare as `f64`), or
/// an error of the same kind at the same byte. Also checks the serde writer
/// writes the parsed value as [`to_string`](crate::to_string) does.
#[cfg(feature = "serde")]
pub fn serde_agrees(data: &[u8]) {
    use crate::ErrorKind;
    let parsed = crate::parse_bytes(data);
    let read = crate::serde::from_slice::<Value>(data);
    let skipped = crate::serde::from_slice::<::serde::de::IgnoredAny>(data);
    match (&parsed, &read) {
        (Ok(p), Ok(r)) => assert!(p == r, "serde reads another value"),
        // A number past f64's range: kept as text by parse, refused as a
        // float by serde.
        (Ok(_), Err(e)) => assert_eq!(e.kind(), ErrorKind::Mismatch, "{e}"),
        (Err(e), Ok(_)) => panic!("serde accepts what parse refuses: {e}"),
        (Err(p), Err(r)) => same_error(p, r),
    }
    match (&parsed, &skipped) {
        (Ok(_), Ok(_)) => {}
        (Ok(_), Err(e)) => panic!("skipping refuses what parse accepts: {e}"),
        (Err(e), Ok(_)) => panic!("skipping accepts what parse refuses: {e}"),
        (Err(p), Err(s)) => same_error(p, s),
    }
    if let Ok(v) = &parsed {
        let written = crate::serde::to_string(v).expect("a value can be written");
        assert_eq!(written, crate::to_string(v), "serde writes another text");
        let pretty = crate::serde::to_string_pretty(v).expect("a value can be written");
        assert_eq!(
            pretty,
            crate::to_string_pretty(v),
            "serde indents otherwise"
        );
    }
}

/// The same error, except that a repeated key may be found before or
/// after another error (the reader without a tree finds it at once, the
/// one that builds a tree when the object closes), and that a number too
/// large for an `f64` stops serde before any error after it.
#[cfg(feature = "serde")]
fn same_error(parsed: &crate::Error, read: &crate::Error) {
    use crate::ErrorKind::{DuplicateKey, Mismatch};
    if parsed.kind() == DuplicateKey || read.kind() == DuplicateKey || read.kind() == Mismatch {
        return;
    }
    assert_eq!(
        (parsed.kind(), parsed.offset()),
        (read.kind(), read.offset()),
        "parse: {parsed}; serde: {read}"
    );
}

#[cfg(test)]
mod tests {
    #[test]
    fn seeds_pass() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds/parse");
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return; // run without the source tree
        };
        for e in entries {
            let data = std::fs::read(e.unwrap().path()).unwrap();
            super::round_trip(&data);
            #[cfg(feature = "serde")]
            super::serde_agrees(&data);
        }
    }

    /// Every JSONTestSuite file: serde reads it as `parse` does, skipping
    /// it too, and writes what `parse` read as `to_string` does.
    #[cfg(feature = "serde")]
    #[test]
    fn the_suite_through_serde() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/suite");
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return; // run without the source tree
        };
        let mut n = 0;
        for e in entries {
            let path = e.unwrap().path();
            if path.extension().is_some_and(|x| x == "json") {
                let data = std::fs::read(&path).unwrap();
                super::serde_agrees(&data);
                n += 1;
            }
        }
        assert!(n > 300, "{n}");
    }
}
