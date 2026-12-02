//! Every giong-json error code has its page under docs/errors/, titled with
//! the code and its summary, naming its `ErrorKind`, and listed in the index;
//! and the messages say what the pages say.

use std::fs;
use std::path::Path;

use giong_json::{ErrorKind, Options};

#[test]
fn every_code_has_its_page() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/errors");
    if !dir.exists() {
        return;
    }
    let index = fs::read_to_string(dir.join("README.md")).unwrap();
    for &kind in ErrorKind::ALL {
        let file = format!("E{:04}.md", kind.number());
        let page = fs::read_to_string(dir.join(&file))
            .unwrap_or_else(|e| panic!("no page docs/errors/{file}: {e}"));
        let title = format!("# GIONG-E{:04}: {}", kind.number(), kind.summary());
        assert_eq!(
            page.lines().next(),
            Some(title.as_str()),
            "docs/errors/{file}"
        );
        assert!(
            page.contains(&format!("`giong_json::ErrorKind::{kind:?}`")),
            "docs/errors/{file} does not name ErrorKind::{kind:?}"
        );
        let row = format!(
            "| [GIONG-E{:04}]({file}) | `ErrorKind::{kind:?}` | {} |",
            kind.number(),
            kind.summary()
        );
        assert!(index.contains(&row), "docs/errors/README.md lacks {row}");
    }
}

#[test]
fn messages_name_code_place_fix_and_page() {
    let err = giong_json::parse("{\n  \"é\": [1,]\n}").unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Syntax);
    assert_eq!((err.line(), err.column(), err.offset()), (2, 11, 13));
    let msg = err.to_string();
    assert!(
        msg.starts_with("GIONG-E4301: the text is not valid JSON: a comma is followed by no item (line 2, column 11, byte 13)"),
        "{msg}"
    );
    assert!(msg.contains(". Fix: "), "{msg}");
    assert!(msg.ends_with("docs/errors/E4301.md"), "{msg}");
    assert_eq!(err.code(), "GIONG-E4301");
    let io: std::io::Error = err.into();
    assert_eq!(io.kind(), std::io::ErrorKind::InvalidData);
}

/// What the pages claim.
#[test]
fn the_pages_tell_the_truth() {
    let kind = |text: &str| giong_json::parse(text).unwrap_err().kind();
    // E4301: no extensions, no byte order mark.
    for text in ["[1,]", "{'a': 1}", "[1] // x", "[True]", "\u{feff}[]"] {
        assert_eq!(kind(text), ErrorKind::Syntax, "{text}");
    }
    // E4302: empty text and cut documents.
    for text in ["", "  ", "[1", "{\"a\":", "\"ab", "tru", "-"] {
        assert_eq!(kind(text), ErrorKind::Truncated, "{text:?}");
    }
    // E4303.
    for text in [
        "\"a\tb\"",
        "\"\\x41\"",
        "\"\\u12\"",
        "\"\\ud83d\"",
        "\"\\ude00\"",
    ] {
        assert_eq!(kind(text), ErrorKind::String, "{text}");
    }
    assert_eq!(
        giong_json::parse_bytes(b"\"\xff\"").unwrap_err().kind(),
        ErrorKind::String
    );
    // E4304, and large numbers are not an error.
    for text in ["012", "+1", ".5", "[-]", "[1.]", "[1e]", "NaN", "-Infinity"] {
        assert_eq!(kind(text), ErrorKind::Number, "{text}");
    }
    assert_eq!(
        giong_json::parse("1e400")
            .unwrap()
            .as_number()
            .unwrap()
            .as_str(),
        Some("1e400")
    );
    assert!(giong_json::Value::from(f64::NAN).is_null());
    // E4305: 128 levels by default, up to MAX_DEPTH.
    let deep = |n: usize| "[".repeat(n) + &"]".repeat(n);
    assert!(giong_json::parse(&deep(128)).is_ok());
    assert_eq!(kind(&deep(129)), ErrorKind::TooDeep);
    assert!(Options::default()
        .max_depth(1000)
        .parse(&deep(1000))
        .is_ok());
    assert!(Options::default()
        .max_depth(giong_json::MAX_DEPTH)
        .parse(&deep(giong_json::MAX_DEPTH))
        .is_ok());
    // E4306: keys compared after escapes; the last value wins when allowed.
    let text = r#"{"a": 1, "\u0061": 2}"#;
    let err = giong_json::parse(text).unwrap_err();
    assert_eq!((err.kind(), err.offset()), (ErrorKind::DuplicateKey, 9));
    assert_eq!(
        Options::default()
            .allow_duplicate_keys(true)
            .parse(text)
            .unwrap()["a"],
        2
    );
    // E4307.
    let err = Options::default().max_bytes(4).parse("[1, 2]").unwrap_err();
    assert_eq!(err.kind(), ErrorKind::TooLarge);
    // E4308.
    for text in ["{\"a\":1}{\"b\":2}", "[] x", "1\0"] {
        assert_eq!(kind(text), ErrorKind::TrailingData, "{text}");
    }
}
