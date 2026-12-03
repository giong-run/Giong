//! JSONTestSuite (https://github.com/nst/JSONTestSuite, test_parsing at
//! 1ef36fa, MIT, copied to tests/suite): every `y_` file is accepted,
//! every `n_` file refused, and each `i_` file (what RFC 8259 leaves to the
//! parser) gets the outcome listed here. The exception: the two `y_` files
//! with a repeated key, refused by default as I-JSON asks.

use std::path::Path;

/// The `i_` files giong-json accepts; every other `i_` file is refused.
/// Large and tiny numbers are kept as written, so they are accepted.
/// Lone surrogate escapes, bytes that are not UTF-8, byte order marks and
/// UTF-16 text are refused (I-JSON, RFC 7493, requires UTF-8 and pairs).
const I_ACCEPTED: &[&str] = &[
    "i_number_double_huge_neg_exp.json",
    "i_number_huge_exp.json",
    "i_number_neg_int_huge_exp.json",
    "i_number_pos_double_huge_exp.json",
    "i_number_real_neg_overflow.json",
    "i_number_real_pos_overflow.json",
    "i_number_real_underflow.json",
    "i_number_too_big_neg_int.json",
    "i_number_too_big_pos_int.json",
    "i_number_very_big_negative_int.json",
    "i_structure_500_nested_arrays.json",
];

/// Valid RFC 8259 that I-JSON (RFC 7493) refuses, and so do the default
/// options: an object with a key twice. They pass with
/// `allow_duplicate_keys(true)`.
const Y_DUPLICATE_KEYS: &[&str] = &[
    "y_object_duplicated_key.json",
    "y_object_duplicated_key_and_value.json",
];

#[test]
fn the_suite() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/suite");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return; // run without the source tree
    };
    let options = giong_json::Options::new().max_depth(giong_json::MAX_DEPTH);
    let mut wrong = Vec::new();
    let mut counts = [0; 3];
    for e in entries {
        let path = e.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        if !name.ends_with(".json") {
            continue;
        }
        let data = std::fs::read(&path).unwrap();
        let ok = if Y_DUPLICATE_KEYS.contains(&name.as_str()) {
            let refused = options.parse_bytes(&data).unwrap_err().kind();
            assert_eq!(refused, giong_json::ErrorKind::DuplicateKey, "{name}");
            options
                .allow_duplicate_keys(true)
                .parse_bytes(&data)
                .is_ok()
        } else {
            options.parse_bytes(&data).is_ok()
        };
        let want = match &name[..2] {
            "y_" => {
                counts[0] += 1;
                true
            }
            "n_" => {
                counts[1] += 1;
                false
            }
            _ => {
                counts[2] += 1;
                I_ACCEPTED.contains(&name.as_str())
            }
        };
        if ok != want {
            wrong.push(format!(
                "{name}: {}",
                if ok { "accepted" } else { "refused" }
            ));
        }
    }
    assert_eq!(counts, [95, 188, 35], "the suite's files");
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The default depth (128) refuses the suite's 500 nested arrays, with the
/// code for depth.
#[test]
fn deep_nesting_is_refused_by_default() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/suite");
    let Ok(data) = std::fs::read(dir.join("i_structure_500_nested_arrays.json")) else {
        return;
    };
    let err = giong_json::parse_bytes(&data).unwrap_err();
    assert_eq!(err.kind(), giong_json::ErrorKind::TooDeep);
}
