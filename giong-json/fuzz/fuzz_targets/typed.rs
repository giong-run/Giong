//! Differential: JSON read into typed Rust values through giong-json's
//! serde backend against serde_json, the way giong-web reads a request
//! body into a handler's struct. Every kind of field serde can ask for is
//! here: booleans, integers up to 128 bits, floats, strings, chars,
//! options, sequences, maps, tuples, unit, newtypes and the four kinds of
//! enum variant; unknown keys are skipped.
//!
//! giong-json may refuse what serde_json takes. What giong-json takes,
//! serde_json must take too, as the same value.
#![no_main]

use std::collections::BTreeMap;

use libfuzzer_sys::fuzz_target;
use serde::Deserialize;

#[derive(Deserialize, Debug, PartialEq)]
struct Body {
    b: Option<bool>,
    u: Option<u64>,
    i: Option<i64>,
    wide: Option<i128>,
    uwide: Option<u128>,
    small: Option<i8>,
    f: Option<f64>,
    s: Option<String>,
    c: Option<char>,
    v: Option<Vec<u32>>,
    m: Option<BTreeMap<String, i32>>,
    e: Option<Vec<Kind>>,
    t: Option<(u8, String)>,
    n: Option<Name>,
    unit: Option<()>,
    nested: Option<Box<Body>>,
}

#[derive(Deserialize, Debug, PartialEq)]
enum Kind {
    Unit,
    Newtype(u16),
    Tuple(u8, bool),
    Struct { x: i32, y: Option<String> },
}

#[derive(Deserialize, Debug, PartialEq)]
struct Name(String);

fn agree<'a, T: Deserialize<'a> + PartialEq + std::fmt::Debug>(data: &'a [u8]) {
    let Ok(ours) = giong_json::serde::from_slice::<T>(data) else {
        return;
    };
    match serde_json::from_slice::<T>(data) {
        Ok(theirs) => assert_eq!(ours, theirs, "the readers read different values"),
        Err(e) => panic!("giong-json took {ours:?}, serde_json refused: {e}"),
    }
}

fuzz_target!(|data: &[u8]| {
    agree::<Body>(data);
    agree::<Vec<Body>>(data);
    agree::<Kind>(data);
});
