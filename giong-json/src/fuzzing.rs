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
        }
    }
}
