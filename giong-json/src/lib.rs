//! # giong-json
//!
//! JSON for giong, in safe Rust with no dependencies.
//!
//! - [`parse`], [`parse_bytes`]: text to a [`Value`], strictly as RFC 8259
//!   and I-JSON (RFC 7493) define it, with limits ([`Options`]): nesting
//!   (128 levels by default), length, and repeated keys refused.
//! - [`to_string`], [`to_string_pretty`], `Display`: a value to text.
//! - [`json!`]: a value written as JSON in Rust code.
//! - With the `serde` feature, `giong_json::serde::from_slice` and `to_string`
//!   read and write any type that derives `Deserialize` and `Serialize`,
//!   as strictly as [`parse`], with no serde_json.
//!
//! Objects ([`Map`]) keep their keys in insertion order. Numbers keep the
//! text they were read from unless they are 64-bit integers, so a value
//! read and written again has the same numbers, digit for digit
//! ([`Number`]). Errors carry a code (`GIONG-E4301` and up), what exactly
//! is wrong, and the line, column and byte where it is.
//!
//! ```
//! use giong_json::json;
//!
//! let v = giong_json::parse(r#"{"name": "Gióng", "tags": ["fast"], "stars": 5}"#)?;
//! assert_eq!(v["name"], "Gióng");
//! assert_eq!(v["stars"].as_u64(), Some(5));
//! assert!(v["missing"]["deeper"].is_null());
//!
//! let reply = json!({ "ok": true, "items": [1, 2, 3], "who": v["name"] });
//! assert_eq!(reply.to_string(), r#"{"ok":true,"items":[1,2,3],"who":"Gióng"}"#);
//!
//! let err = giong_json::parse(r#"{"a": 1,}"#).unwrap_err();
//! assert_eq!(err.kind(), giong_json::ErrorKind::Syntax);
//! assert!(err.to_string().starts_with("GIONG-E4301"));
//! # Ok::<(), giong_json::Error>(())
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod error;
pub mod map;
mod number;
mod parse;
#[cfg(feature = "serde")]
mod read_float;
#[cfg(feature = "serde")]
pub mod serde;
mod shortest;
mod shortest_tables;
mod to_json;
mod value;
mod write;

pub use error::{Error, ErrorKind};
pub use map::Map;
pub use number::Number;
pub use parse::{parse, parse_bytes, Options, MAX_DEPTH};
pub use to_json::ToJson;
pub use value::{Key, Value};

/// `v` as compact JSON.
pub fn to_string(v: &Value) -> String {
    let mut out = String::with_capacity(128);
    write::compact(&mut out, v);
    out
}

/// `v` as JSON indented by two spaces per level, as serde_json's
/// `to_string_pretty` writes it.
pub fn to_string_pretty(v: &Value) -> String {
    let mut out = String::with_capacity(256);
    write::pretty(&mut out, v, 0);
    out
}

/// `v` as compact JSON bytes.
pub fn to_vec(v: &Value) -> Vec<u8> {
    to_string(v).into_bytes()
}

/// `v` as indented JSON bytes.
pub fn to_vec_pretty(v: &Value) -> Vec<u8> {
    to_string_pretty(v).into_bytes()
}

/// Appends `v` as compact JSON to `out`.
pub fn write_to(out: &mut String, v: &Value) {
    write::compact(out, v);
}

/// Appends `s` to `out` as a JSON string, quotes and escapes included.
pub fn write_str(out: &mut String, s: &str) {
    write::write_str(out, s);
}

/// Builds a [`Value`] from JSON written in Rust code.
///
/// Literals `null`, `true`, `false`, numbers and strings, arrays `[...]`
/// and objects `{...}` nest as in JSON; anything else is a Rust
/// expression, turned into a value by reference with [`ToJson`], so it is
/// not moved. Keys are string literals, or any expression in parentheses
/// that gives a string.
///
/// ```
/// use giong_json::json;
///
/// let id = 7;
/// let key = String::from("dynamic");
/// let v = json!({
///     "id": id,
///     "tags": ["a", "b"],
///     "nested": { "none": null, "sum": 1 + 2 },
///     (key): [id * 2, null],
/// });
/// assert_eq!(v["nested"]["sum"], 3);
/// assert_eq!(v["dynamic"][0], 14);
/// ```
#[macro_export]
macro_rules! json {
    (null) => {
        $crate::Value::Null
    };
    ([]) => {
        $crate::Value::Array(::std::vec::Vec::new())
    };
    ([ $($tt:tt)+ ]) => {
        $crate::Value::Array($crate::__json_array!([] $($tt)+))
    };
    ({}) => {
        $crate::Value::Object($crate::Map::new())
    };
    ({ $($tt:tt)+ }) => {
        $crate::Value::Object({
            let mut map = $crate::Map::new();
            $crate::__json_object!(map $($tt)+);
            map
        })
    };
    ($other:expr) => {
        $crate::ToJson::to_json(&$other)
    };
}

/// The items of a `json!` array. Not part of the API.
#[doc(hidden)]
#[macro_export]
macro_rules! __json_array {
    // Done.
    ([ $($done:expr,)* ]) => {
        ::std::vec![$($done,)*]
    };
    // The next item is null, an array or an object.
    ([ $($done:expr,)* ] null $(, $($rest:tt)*)?) => {
        $crate::__json_array!([ $($done,)* $crate::Value::Null, ] $($($rest)*)?)
    };
    ([ $($done:expr,)* ] [ $($inner:tt)* ] $(, $($rest:tt)*)?) => {
        $crate::__json_array!([ $($done,)* $crate::json!([ $($inner)* ]), ] $($($rest)*)?)
    };
    ([ $($done:expr,)* ] { $($inner:tt)* } $(, $($rest:tt)*)?) => {
        $crate::__json_array!([ $($done,)* $crate::json!({ $($inner)* }), ] $($($rest)*)?)
    };
    // Any other item is an expression, up to the next comma.
    ([ $($done:expr,)* ] $next:expr $(, $($rest:tt)*)?) => {
        $crate::__json_array!([ $($done,)* $crate::ToJson::to_json(&$next), ] $($($rest)*)?)
    };
}

/// The keys and values of a `json!` object. Not part of the API.
#[doc(hidden)]
#[macro_export]
macro_rules! __json_object {
    // Its value: null, an array, an object, or an expression.
    (@value $map:ident ($key:expr) null $(, $($rest:tt)*)?) => {
        $map.insert(::std::string::String::from($key), $crate::Value::Null);
        $crate::__json_object!($map $($($rest)*)?);
    };
    (@value $map:ident ($key:expr) [ $($inner:tt)* ] $(, $($rest:tt)*)?) => {
        $map.insert(::std::string::String::from($key), $crate::json!([ $($inner)* ]));
        $crate::__json_object!($map $($($rest)*)?);
    };
    (@value $map:ident ($key:expr) { $($inner:tt)* } $(, $($rest:tt)*)?) => {
        $map.insert(::std::string::String::from($key), $crate::json!({ $($inner)* }));
        $crate::__json_object!($map $($($rest)*)?);
    };
    (@value $map:ident ($key:expr) $value:expr $(, $($rest:tt)*)?) => {
        $map.insert(::std::string::String::from($key), $crate::ToJson::to_json(&$value));
        $crate::__json_object!($map $($($rest)*)?);
    };
    // Done.
    ($map:ident) => {};
    // A key: a literal or a parenthesised expression.
    ($map:ident $key:literal : $($rest:tt)+) => {
        $crate::__json_object!(@value $map ($key) $($rest)+);
    };
    ($map:ident ($key:expr) : $($rest:tt)+) => {
        $crate::__json_object!(@value $map ($key) $($rest)+);
    };
}

/// Entry points for the fuzz targets in `giong-json/fuzz`, built only for
/// them (`cargo fuzz` sets `--cfg fuzzing`) and the tests. Not part of the
/// API.
#[cfg(any(test, fuzzing))]
#[doc(hidden)]
pub mod fuzzing;
