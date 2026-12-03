//! The serde backend (feature `serde`): typed values read and written as
//! serde_json reads and writes them, except where giong-json is stricter;
//! and errors with their kinds and places. (Every JSONTestSuite file is
//! read through serde too, by `src/fuzzing.rs`'s tests.)

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};

use giong_json::{ErrorKind, Options, Value};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
struct Order {
    id: u64,
    customer: String,
    note: Option<String>,
    lines: Vec<Line>,
    status: Status,
    tags: BTreeMap<String, i32>,
    by_day: HashMap<u32, f64>,
    pair: (i8, bool),
    unit: (),
    shape: Shape,
    wrapped: Wrapper,
    big: i128,
    huge: u128,
    letter: char,
    #[serde(with = "bytes")]
    raw: Vec<u8>,
    small: f32,
    extra: Value,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
struct Line {
    sku: String,
    qty: u16,
    price: f64,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
enum Status {
    Open,
    Paid(u64),
    Shipped { carrier: String, at: i64 },
    Split(u8, u8),
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
#[serde(tag = "kind")]
enum Shape {
    Circle { r: f64 },
    Square { side: f64 },
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
struct Wrapper(String);

mod bytes {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(v)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        Vec::<u8>::deserialize(d)
    }
}

fn order(status: Status) -> Order {
    Order {
        id: u64::MAX,
        customer: "Lê \"Gióng\" \\ 🚀\n\u{1}".into(),
        note: None,
        lines: vec![
            Line {
                sku: "A-1".into(),
                qty: 3,
                price: 19.99,
            },
            Line {
                sku: String::new(),
                qty: 0,
                price: -0.0,
            },
        ],
        status,
        tags: [("x".to_owned(), -5), ("é".to_owned(), i32::MIN)].into(),
        by_day: [(7, 1e300), (1, 1.5e-7)].into(),
        pair: (-128, true),
        unit: (),
        shape: Shape::Circle { r: 2.5 },
        wrapped: Wrapper("w".into()),
        big: i128::MIN,
        huge: u128::MAX,
        letter: 'ß',
        raw: vec![0, 255, 7],
        small: 0.1,
        extra: giong_json::json!({ "n": [1, -2, 3.5, null, true, "s"], "o": {} }),
    }
}

fn statuses() -> Vec<Status> {
    vec![
        Status::Open,
        Status::Paid(9),
        Status::Shipped {
            carrier: "VN Post".into(),
            at: -1,
        },
        Status::Split(1, 2),
    ]
}

/// serde_json's text for `order`, with `extra` as serde_json writes it.
fn serde_json_text<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v).unwrap()
}

#[test]
fn typed_values_write_as_serde_json_writes_them() {
    for status in statuses() {
        let o = order(status);
        let ours = giong_json::serde::to_string(&o).unwrap();
        // serde_json writes a map in its iteration order; HashMap order is
        // the same for the same map in one process.
        assert_eq!(ours, serde_json_text(&o));
        assert_eq!(
            giong_json::serde::to_string_pretty(&o).unwrap(),
            serde_json::to_string_pretty(&o).unwrap()
        );
        assert_eq!(
            giong_json::serde::to_vec(&o).unwrap(),
            serde_json::to_vec(&o).unwrap()
        );
    }
}

#[test]
fn typed_values_read_back_as_serde_json_reads_them() {
    for status in statuses() {
        let o = order(status);
        let text = serde_json_text(&o);
        let ours: Order = giong_json::serde::from_str(&text).unwrap();
        let theirs: Order = serde_json::from_str(&text).unwrap();
        assert_eq!(ours, theirs);
        assert_eq!(ours, o);
        let from_bytes: Order = giong_json::serde::from_slice(text.as_bytes()).unwrap();
        assert_eq!(from_bytes, o);
        let pretty = serde_json::to_string_pretty(&o).unwrap();
        assert_eq!(giong_json::serde::from_str::<Order>(&pretty).unwrap(), o);
    }
}

#[test]
fn empty_and_nested_containers_indent_as_serde_json_does() {
    #[derive(Serialize)]
    struct S {
        a: Vec<u8>,
        b: BTreeMap<String, u8>,
        c: Vec<Vec<u8>>,
        d: (),
        e: Option<Vec<u8>>,
        f: Status,
        g: Status,
        h: Status,
        i: Status,
        j: Empty,
        k: [u8; 0],
    }
    #[derive(Serialize)]
    struct Empty {}
    let s = S {
        a: vec![],
        b: BTreeMap::new(),
        c: vec![vec![], vec![1]],
        d: (),
        e: Some(vec![]),
        f: Status::Open,
        g: Status::Paid(1),
        h: Status::Shipped {
            carrier: String::new(),
            at: 0,
        },
        i: Status::Split(0, 0),
        j: Empty {},
        k: [],
    };
    assert_eq!(
        giong_json::serde::to_string_pretty(&s).unwrap(),
        serde_json::to_string_pretty(&s).unwrap()
    );
    assert_eq!(
        giong_json::serde::to_string(&s).unwrap(),
        serde_json::to_string(&s).unwrap()
    );
}

#[test]
fn strings_without_escapes_are_borrowed() {
    #[derive(Deserialize, Debug)]
    struct B<'a> {
        name: &'a str,
        #[serde(borrow)]
        maybe: Cow<'a, str>,
    }
    let text = r#"{"name": "plain", "maybe": "also plain"}"#;
    let b: B = giong_json::serde::from_str(text).unwrap();
    assert_eq!(b.name, "plain");
    assert!(matches!(b.maybe, Cow::Borrowed("also plain")));
    // An escaped string cannot be borrowed: a `&str` field refuses it.
    let err = giong_json::serde::from_str::<B>(r#"{"name": "a\nb", "maybe": ""}"#).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Mismatch);
    let b: B = giong_json::serde::from_str(r#"{"name": "", "maybe": "a\nb"}"#).unwrap();
    assert!(matches!(b.maybe, Cow::Owned(ref s) if s == "a\nb"));
}

#[test]
fn values_maps_and_numbers_round_trip_through_serde() {
    // Number text is written digit for digit by this crate's writer.
    let text = r#"{"a":1.50,"b":-0,"c":1E400,"d":123456789012345678901234567890,"e":[{}],"f":"x"}"#;
    let v = giong_json::parse(text).unwrap();
    assert_eq!(giong_json::serde::to_string(&v).unwrap(), text);
    assert_eq!(giong_json::serde::to_string(&v).unwrap(), v.to_string());
    // To another format, number text is a string.
    let other = serde_json::to_value(&v).unwrap();
    assert_eq!(other["a"], serde_json::json!("1.50"));
    assert_eq!(other["e"], serde_json::json!([{}]));
    // Read through serde, a number that is not a 64-bit integer is an f64.
    let read: Value = giong_json::serde::from_str(r#"{"a": 1.50, "b": [7, -7]}"#).unwrap();
    assert_eq!(read["a"].as_f64(), Some(1.5));
    assert_eq!(read["a"].as_number().unwrap().as_str(), None);
    assert_eq!(read["b"][1], -7);
    let m: giong_json::Map = giong_json::serde::from_str(r#"{"z": 1, "a": 2}"#).unwrap();
    assert_eq!(m.keys().collect::<Vec<_>>(), ["z", "a"]);
    let n: giong_json::Number = giong_json::serde::from_str("-12").unwrap();
    assert_eq!(n.as_i64(), Some(-12));
    // From another format.
    let from_other: Value = serde_json::from_str(r#"{"k": [1, 2.5, "s", null]}"#).unwrap();
    assert_eq!(from_other, giong_json::json!({ "k": [1, 2.5, "s", null] }));
}

#[test]
fn floats_are_read_correctly_rounded() {
    // serde_json without `float_roundtrip` reads some of these one unit off.
    for text in [
        "2e-75",
        "0.1",
        "1.7976931348623157e308",
        "5e-324",
        "9007199254740993",
        "0.30000000000000004",
        "123456789.123456789e-3",
    ] {
        let ours: f64 = giong_json::serde::from_str(text).unwrap();
        assert_eq!(ours, text.parse::<f64>().unwrap(), "{text}");
    }
    let err = giong_json::serde::from_str::<f64>("1e400").unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Mismatch);
    assert_eq!(giong_json::serde::from_str::<f32>("0.1").unwrap(), 0.1f32);
    assert_eq!(giong_json::serde::from_str::<f64>("-7").unwrap(), -7.0);
}

#[test]
fn mismatches_are_coded_and_placed() {
    #[derive(Deserialize, Debug)]
    #[allow(dead_code)]
    struct P {
        id: u32,
        name: String,
    }
    let cases: &[(&str, usize, &str)] = &[
        (
            r#"{"id": "7", "name": "a"}"#,
            7,
            "invalid type: string \"7\", expected u32",
        ),
        (
            r#"{"id": -1, "name": "a"}"#,
            7,
            "invalid value: integer `-1`, expected u32",
        ),
        (r#"{"id": 4294967296, "name": "a"}"#, 7, "expected u32"),
        (
            r#"{"id": 1.5, "name": "a"}"#,
            7,
            "invalid type: floating point",
        ),
        (r#"{"id": 1}"#, 0, "missing field `name`"),
        (
            r#"[1, "a"]"#,
            0,
            "invalid type: sequence, expected struct P",
        ),
        (
            r#"{"id": 1, "name": null}"#,
            18,
            "invalid type: null, expected a string",
        ),
    ];
    for (text, at, detail) in cases {
        let err = giong_json::serde::from_str::<P>(text).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Mismatch, "{text}: {err}");
        assert_eq!(err.offset(), *at, "{text}: {err}");
        assert!(err.detail().contains(detail), "{text}: {err}");
        assert!(err
            .to_string()
            .starts_with("GIONG-E4309: the JSON does not fit the Rust type"));
        assert!(err.to_string().contains("E4309.md"));
    }
    // Tuples and arrays of a fixed length.
    let err = giong_json::serde::from_str::<(u8, u8)>("[1, 2, 3]").unwrap_err();
    assert_eq!((err.kind(), err.offset()), (ErrorKind::Mismatch, 5));
    let err = giong_json::serde::from_str::<(u8, u8)>("[1]").unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Mismatch);
    // An enum variant is an object with one key.
    let err = giong_json::serde::from_str::<Status>(r#"{"Paid": 1, "Open": null}"#).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Mismatch);
    let err = giong_json::serde::from_str::<Status>(r#""Nope""#).unwrap_err();
    assert!(err.detail().contains("unknown variant `Nope`"), "{err}");
    assert_eq!(
        giong_json::serde::from_str::<Status>(r#"{"Open": null}"#).unwrap(),
        Status::Open
    );
    // Keys read as numbers.
    let err = giong_json::serde::from_str::<HashMap<u8, u8>>(r#"{"1": 1, "x": 2}"#).unwrap_err();
    assert_eq!((err.kind(), err.offset()), (ErrorKind::Mismatch, 9));
    let m: HashMap<i64, bool> = giong_json::serde::from_str(r#"{"-3": true}"#).unwrap();
    assert!(m[&-3]);
}

#[test]
fn text_that_is_not_json_gets_the_errors_parse_gives() {
    for text in [
        "",
        "[1, 2,]",
        "{\"a\":1,}",
        "{'a':1}",
        "[1 2]",
        "tru",
        "True",
        "01",
        "1.",
        "+1",
        "NaN",
        "\"a\tb\"",
        "\"\\x\"",
        "\"\\ud800\"",
        "1 2",
        "[1] // c",
        "{\"a\" 1}",
        "{\"a\":1 \"b\":2}",
        "[[[",
        "{\"a\":[1,{\"b\":}]}",
        "[,1]",
        "{,}",
    ] {
        let want = giong_json::parse(text).unwrap_err();
        let got = giong_json::serde::from_str::<Value>(text).unwrap_err();
        assert_eq!(
            (got.kind(), got.offset(), got.detail()),
            (want.kind(), want.offset(), want.detail()),
            "{text:?}"
        );
        let skipped = giong_json::serde::from_str::<serde::de::IgnoredAny>(text).unwrap_err();
        assert_eq!(
            (skipped.kind(), skipped.offset()),
            (want.kind(), want.offset()),
            "{text:?}"
        );
    }
    let err = giong_json::serde::from_slice::<Value>(b"\"\xff\"").unwrap_err();
    assert_eq!(err.kind(), ErrorKind::String);
}

#[test]
fn repeated_keys_are_refused_at_the_repeat() {
    let text = r#"{"a": 1, "b": 2, "a": 3}"#;
    for err in [
        giong_json::serde::from_str::<BTreeMap<String, u8>>(text).unwrap_err(),
        giong_json::serde::from_str::<Value>(text).unwrap_err(),
        giong_json::serde::from_str::<serde::de::IgnoredAny>(text).unwrap_err(),
    ] {
        assert_eq!(
            (err.kind(), err.offset()),
            (ErrorKind::DuplicateKey, 17),
            "{err}"
        );
    }
    // A struct field, refused by the derived impl, placed at the key.
    #[derive(Deserialize, Debug)]
    #[allow(dead_code)]
    struct S {
        a: u8,
        b: u8,
    }
    let err = giong_json::serde::from_str::<S>(text).unwrap_err();
    assert_eq!(
        (err.kind(), err.offset()),
        (ErrorKind::DuplicateKey, 17),
        "{err}"
    );
    assert!(err.detail().contains("`a`"), "{err}");
    // Past the first keys, where the set takes over.
    let mut long = String::from("{");
    for i in 0..40 {
        long += &format!("\"k{i}\": {i}, ");
    }
    let at = long.len();
    long += "\"k3\": 0}";
    let err = giong_json::serde::from_str::<HashMap<String, u8>>(&long).unwrap_err();
    assert_eq!((err.kind(), err.offset()), (ErrorKind::DuplicateKey, at));
    // An escaped spelling of the same key is the same key.
    let err = giong_json::serde::from_str::<Value>(r#"{"a": 1, "\u0061": 2}"#).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::DuplicateKey);
    // Allowed: the last value wins, in the first key's place.
    let opts = Options::new().allow_duplicate_keys(true);
    let v: Value = giong_json::serde::from_slice_with(text.as_bytes(), &opts).unwrap();
    assert_eq!(v.to_string(), r#"{"a":3,"b":2}"#);
}

#[test]
fn limits_apply() {
    let deep = "[".repeat(129) + &"]".repeat(129);
    let err = giong_json::serde::from_str::<Value>(&deep).unwrap_err();
    assert_eq!((err.kind(), err.offset()), (ErrorKind::TooDeep, 128));
    let err = giong_json::serde::from_str::<serde::de::IgnoredAny>(&deep).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::TooDeep);
    let ok = "[".repeat(128) + &"]".repeat(128);
    giong_json::serde::from_str::<Value>(&ok).unwrap();
    let opts = Options::new().max_bytes(4);
    let err = giong_json::serde::from_slice_with::<Vec<u8>>(b"[1,2]", &opts).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::TooLarge);
    let v: Vec<u8> = giong_json::serde::from_slice_with(b"[12]", &opts).unwrap();
    assert_eq!(v, [12]);
    let err = giong_json::serde::from_str::<u8>("1 2").unwrap_err();
    assert_eq!((err.kind(), err.offset()), (ErrorKind::TrailingData, 2));
}

#[test]
fn values_json_cannot_write_are_refused() {
    for f in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let err = giong_json::serde::to_string(&[f]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unwritable);
        assert_eq!((err.line(), err.column(), err.offset()), (0, 0, 0));
        let text = err.to_string();
        assert!(
            text.starts_with("GIONG-E4310: the value cannot be written as JSON: a float is NaN"),
            "{text}"
        );
        assert!(!text.contains("line"), "{text}");
    }
    assert_eq!(
        giong_json::serde::to_string(&f32::NAN).unwrap_err().kind(),
        ErrorKind::Unwritable
    );
    let mut m = BTreeMap::new();
    m.insert(vec![1u8], 1);
    let err = giong_json::serde::to_string(&m).unwrap_err();
    assert!(err.detail().contains("map key"), "{err}");
    // Keys that are numbers, bools and chars are written as strings.
    let m: BTreeMap<i32, u8> = [(-1, 1), (2, 2)].into();
    assert_eq!(
        giong_json::serde::to_string(&m).unwrap(),
        r#"{"-1":1,"2":2}"#
    );
    let m: BTreeMap<bool, u8> = [(true, 1)].into();
    assert_eq!(
        giong_json::serde::to_string(&m).unwrap(),
        serde_json::to_string(&m).unwrap()
    );
    let m: BTreeMap<char, u8> = [('"', 1)].into();
    assert_eq!(
        giong_json::serde::to_string(&m).unwrap(),
        serde_json::to_string(&m).unwrap()
    );
    // A Serialize impl's own error.
    struct Fails;
    impl Serialize for Fails {
        fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("no"))
        }
    }
    let err = giong_json::serde::to_string(&Fails).unwrap_err();
    assert_eq!((err.kind(), err.detail()), (ErrorKind::Unwritable, "no"));
}

#[test]
fn floats_write_in_the_fewest_digits() {
    for f in [
        0.1f64,
        1e16,
        1.5e-7,
        123456.789,
        -0.0,
        1e-5,
        9_999_999_999_999_998.0,
        5e-324,
    ] {
        assert_eq!(
            giong_json::serde::to_string(&f).unwrap(),
            serde_json::to_string(&f).unwrap(),
            "{f}"
        );
    }
    for f in [
        0.1f32,
        1e16,
        1e13,
        1e14,
        1.5e-7,
        1.9073485e-6,
        3.4028235e38,
        1e-45,
        16777216.0,
    ] {
        assert_eq!(
            giong_json::serde::to_string(&f).unwrap(),
            serde_json::to_string(&f).unwrap(),
            "{f}"
        );
    }
}

#[test]
fn random_floats_read_as_the_standard_library_reads_them() {
    // xorshift64*: a fixed sample of number texts with 0 to 25 fraction
    // digits, leading zeros and exponents, every run.
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move || {
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    };
    for _ in 0..200_000 {
        let mut text = String::new();
        if next() % 2 == 0 {
            text.push('-');
        }
        let int_digits = next() % 12;
        if int_digits == 0 {
            text.push('0');
        } else {
            text.push(char::from(b'1' + (next() % 9) as u8));
            for _ in 1..int_digits {
                text.push(char::from(b'0' + (next() % 10) as u8));
            }
        }
        let fraction = next() % 26;
        if fraction > 0 {
            text.push('.');
            let zeros = next() % 4;
            for i in 0..fraction {
                let d = if i < zeros { 0 } else { next() % 10 };
                text.push(char::from(b'0' + d as u8));
            }
        }
        if next() % 3 == 0 {
            text.push(if next() % 2 == 0 { 'e' } else { 'E' });
            match next() % 3 {
                0 => text.push('-'),
                1 => text.push('+'),
                _ => {}
            }
            text.push_str(&(next() % 330).to_string());
        }
        let want: f64 = text.parse().unwrap();
        match giong_json::serde::from_str::<f64>(&text) {
            Ok(got) => assert_eq!(got.to_bits(), want.to_bits(), "{text}"),
            Err(e) => assert!(!want.is_finite(), "{text}: {e}"),
        }
    }
}
