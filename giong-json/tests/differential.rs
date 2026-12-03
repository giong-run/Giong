//! giong-json against serde_json, both ways, on documents of many shapes.

use giong_json::{json, ErrorKind, Map, Number, Value};

/// A small deterministic generator (xorshift).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn string(r: &mut Rng) -> String {
    const PIECES: &[&str] = &[
        "a",
        "key",
        " ",
        "é",
        "€",
        "😀",
        "\"",
        "\\",
        "/",
        "\n",
        "\t",
        "\u{0}",
        "\u{1f}",
        "\u{7f}",
        "\u{2028}",
        "id",
        "xyz0123456789",
    ];
    (0..r.below(8))
        .map(|_| PIECES[r.below(PIECES.len() as u64) as usize])
        .collect()
}

fn float(r: &mut Rng) -> f64 {
    match r.below(4) {
        0 => (r.next() as i64 as f64) / 1e6,
        1 => f64::from_bits(r.next() >> 2) * if r.below(2) == 0 { 1.0 } else { -1.0 },
        2 => (r.below(1_000_000) as f64) * 10f64.powi(r.below(40) as i32 - 20),
        _ => [
            0.0,
            -0.0,
            0.1,
            1.0,
            1e16,
            1e-5,
            9_999_999_999_999_998.0, // the largest float below 1e16
            5e-324,
            f64::MAX,
        ][r.below(9) as usize],
    }
}

fn value(r: &mut Rng, depth: u32) -> Value {
    match r.below(if depth > 5 { 6 } else { 9 }) {
        0 => Value::Null,
        1 => Value::Bool(r.below(2) == 0),
        2 => Value::from(r.next()),
        3 => Value::from(r.next() as i64),
        4 => Value::from(float(r)),
        5 => Value::from(string(r)),
        6 | 7 => (0..r.below(6)).map(|_| value(r, depth + 1)).collect(),
        _ => {
            let mut m = Map::new();
            for i in 0..r.below(14) {
                m.insert(format!("{}{i}", string(r)), value(r, depth + 1));
            }
            Value::Object(m)
        }
    }
}

fn to_serde(v: &Value) -> serde_json::Value {
    match v {
        Value::Null => serde_json::Value::Null,
        Value::Bool(b) => serde_json::Value::Bool(*b),
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                u.into()
            } else if let Some(i) = n.as_i64() {
                i.into()
            } else {
                serde_json::Number::from_f64(n.as_f64()).map_or(serde_json::Value::Null, Into::into)
            }
        }
        Value::String(s) => serde_json::Value::String(s.clone()),
        Value::Array(a) => serde_json::Value::Array(a.iter().map(to_serde).collect()),
        Value::Object(m) => {
            serde_json::Value::Object(m.iter().map(|(k, v)| (k.clone(), to_serde(v))).collect())
        }
    }
}

/// Whether two values are the same document: numbers compared as serde_json
/// reads them (integers exactly, others as the nearest f64).
fn same(ours: &Value, theirs: &serde_json::Value) -> bool {
    match (ours, theirs) {
        (Value::Null, serde_json::Value::Null) => true,
        (Value::Bool(a), serde_json::Value::Bool(b)) => a == b,
        (Value::Number(a), serde_json::Value::Number(b)) => match (a.as_u64(), a.as_i64()) {
            (Some(u), _) => b.as_u64() == Some(u),
            (None, Some(i)) => b.as_i64() == Some(i),
            _ => b
                .as_f64()
                .is_some_and(|f| f == a.as_f64() || (f.is_nan() && a.as_f64().is_nan())),
        },
        (Value::String(a), serde_json::Value::String(b)) => a == b,
        (Value::Array(a), serde_json::Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| same(x, y))
        }
        (Value::Object(a), serde_json::Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|((ka, va), (kb, vb))| ka == kb && same(va, vb))
        }
        _ => false,
    }
}

#[test]
fn what_we_write_serde_json_reads_and_writes_the_same() {
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    let mut ties = 0;
    for _ in 0..3000 {
        let v = value(&mut r, 0);
        let compact = giong_json::to_string(&v);
        let theirs: serde_json::Value =
            serde_json::from_str(&compact).unwrap_or_else(|e| panic!("{e}: {compact}"));
        assert!(same(&v, &theirs), "{compact}");
        // Values made in code are written as serde_json writes them, compact
        // and indented, byte for byte except where a float has two shortest
        // forms (3645055083840.65625 as ...6563 or ...6562): then both texts
        // must read as the same value.
        let s = to_serde(&v);
        for (ours, theirs) in [
            (compact.clone(), serde_json::to_string(&s).unwrap()),
            (
                giong_json::to_string_pretty(&v),
                serde_json::to_string_pretty(&s).unwrap(),
            ),
        ] {
            if ours != theirs {
                ties += 1;
                assert_eq!(ours.len(), theirs.len(), "{ours}\n{theirs}");
                assert!(giong_json::parse(&theirs).unwrap() == v, "{ours}\n{theirs}");
            }
        }
        assert_eq!(compact.len(), v.compact_len());
    }
    assert!(ties < 30, "{ties} documents written differently");
}

#[test]
fn what_serde_json_writes_we_read_the_same() {
    let mut r = Rng(42);
    for _ in 0..3000 {
        let s = to_serde(&value(&mut r, 0));
        for text in [
            serde_json::to_string(&s).unwrap(),
            serde_json::to_string_pretty(&s).unwrap(),
        ] {
            let ours = giong_json::parse(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
            assert!(same(&ours, &s), "{text}");
        }
    }
}

#[test]
fn numbers_read_back_exactly_as_written() {
    for text in [
        "0",
        "-0",
        "1",
        "-1",
        "1.0",
        "1.50",
        "1e2",
        "1E+2",
        "-1.5e-7",
        "0.1",
        "123456789012345678901234567890",
        "-9223372036854775809",
        "18446744073709551615",
        "18446744073709551616",
        "1e400",
        "4.9e-324",
        "2.2250738585072014e-308",
        "3.141592653589793238462643383279",
    ] {
        let v = giong_json::parse(text).unwrap();
        assert_eq!(giong_json::to_string(&v), text, "written back");
        let theirs: serde_json::Value =
            serde_json::from_str(text).unwrap_or(serde_json::Value::Null);
        if let serde_json::Value::Number(n) = theirs {
            if let Some(f) = n.as_f64() {
                assert_eq!(v.as_f64().unwrap().to_bits(), f.to_bits(), "{text} as f64");
            }
        }
    }
}

/// Bytes changed at random in valid documents: both parsers accept or
/// both refuse, except where giong-json is stricter by design (a repeated
/// key), and when both accept they read the same document.
#[test]
fn damaged_documents_are_judged_like_serde_json() {
    let mut r = Rng(7);
    const BYTES: &[u8] = b"{}[],:\"\\ 0123456789-+.eEtrufalsn\n\x01\xc3\xa9\xff";
    let mut stricter = 0;
    let mut looser = 0;
    for _ in 0..20_000 {
        let mut text = giong_json::to_string(&value(&mut r, 0)).into_bytes();
        if text.is_empty() {
            continue;
        }
        for _ in 0..1 + r.below(3) {
            if text.is_empty() {
                break;
            }
            let i = r.below(text.len() as u64) as usize;
            match r.below(3) {
                0 => text[i] = BYTES[r.below(BYTES.len() as u64) as usize],
                1 => {
                    text.remove(i);
                }
                _ => text.insert(i, BYTES[r.below(BYTES.len() as u64) as usize]),
            }
        }
        let ours = giong_json::parse_bytes(&text);
        let theirs = serde_json::from_slice::<serde_json::Value>(&text);
        match (&ours, &theirs) {
            (Ok(o), Ok(t)) => assert!(same(o, t), "{}", String::from_utf8_lossy(&text)),
            (Err(e), Ok(_)) if e.kind() == ErrorKind::DuplicateKey => stricter += 1,
            // Numbers past f64's range are kept as written; serde_json
            // refuses them.
            (Ok(_), Err(e)) if e.to_string().starts_with("number out of range") => looser += 1,
            (Err(e), Ok(_)) => panic!(
                "we refuse what serde_json accepts: {e}: {}",
                String::from_utf8_lossy(&text)
            ),
            (Ok(_), Err(e)) => panic!(
                "we accept what serde_json refuses: {e}: {}",
                String::from_utf8_lossy(&text)
            ),
            (Err(_), Err(_)) => {}
        }
    }
    assert!(stricter < 2000 && looser < 200, "{stricter} {looser}");
}

#[test]
fn the_macro_matches_serde_json_s() {
    let name = String::from("Gióng");
    let tags = vec!["fast", "lean"];
    let n: Option<u32> = None;
    let ours = json!({
        "name": name,
        "tags": tags,
        "nested": { "list": [1, -2, 3.5, null, true, [], {}], "none": n },
        ("dyn".to_owned() + "amic"): name.len(),
        "last": [ { "a": 1 }, [ null ] ],
    });
    let theirs = serde_json::json!({
        "name": name,
        "tags": tags,
        "nested": { "list": [1, -2, 3.5, null, true, [], {}], "none": n },
        ("dyn".to_owned() + "amic"): name.len(),
        "last": [ { "a": 1 }, [ null ] ],
    });
    assert_eq!(
        giong_json::to_string(&ours),
        serde_json::to_string(&theirs).unwrap()
    );
    // `name` and `tags` were not moved.
    assert_eq!(name.len() + tags.len(), 8);
    assert_eq!(json!(null), Value::Null);
    assert_eq!(json!([]), Value::Array(vec![]));
    assert_eq!(json!(Number::from(3)), 3);
}
