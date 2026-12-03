//! serde without serde_json (feature `serde`): any `Deserialize` type read
//! from JSON text, any `Serialize` type written as JSON text.
//!
//! ```
//! use serde::{Deserialize, Serialize};
//!
//! #[derive(Deserialize, Serialize, Debug, PartialEq)]
//! struct User<'a> {
//!     name: &'a str,
//!     stars: u32,
//!     tags: Vec<String>,
//! }
//!
//! let user: User = giong_json::serde::from_str(r#"{"name": "Gióng", "stars": 5, "tags": []}"#)?;
//! assert_eq!(user.stars, 5);
//! assert_eq!(
//!     giong_json::serde::to_string(&user)?,
//!     r#"{"name":"Gióng","stars":5,"tags":[]}"#
//! );
//!
//! let err = giong_json::serde::from_str::<User>(r#"{"name": "Gióng", "stars": "5", "tags": []}"#)
//!     .unwrap_err();
//! assert_eq!(err.kind(), giong_json::ErrorKind::Mismatch);
//! assert!(err.to_string().starts_with("GIONG-E4309"));
//! # Ok::<(), giong_json::Error>(())
//! ```
//!
//! Reading is as strict as [`parse`](crate::parse), and reads the text
//! straight into the type, with no [`Value`](crate::Value) in between:
//!
//! - Text that is not JSON gets the same errors and places as `parse`
//!   (`GIONG-E4301` to `GIONG-E4308`); valid JSON that does not fit the
//!   type gets `GIONG-E4309` ([`ErrorKind::Mismatch`](crate::ErrorKind)),
//!   placed at the start of the value that does not fit.
//! - An object that repeats a key is refused (`GIONG-E4306`), unless
//!   [`Options::allow_duplicate_keys`](crate::Options::allow_duplicate_keys).
//!   For a struct, the derived impl refuses a repeated field; a repeated
//!   key the struct does not declare is skipped like any unknown key.
//! - A struct is read from an object only, not from an array of its
//!   fields in order (serde_json takes both).
//! - Strings without escapes are borrowed from the input: `&str` fields
//!   work, and `String` fields are one copy.
//! - Floats are read correctly rounded, in the same pass that checks the
//!   number (serde_json needs its `float_roundtrip` feature for that); a
//!   number too large for an `f64` is refused rather than read as infinity.
//! - Nesting stops at [`Options::max_depth`](crate::Options::max_depth)
//!   (128 by default). Reading recurses, so a deeper limit needs a
//!   thread with a larger stack.
//!
//! Writing goes straight into bytes, as serde_json writes: compact or
//! indented by two spaces, enums tagged externally, bytes as arrays of
//! numbers, map keys that are numbers or `bool` as strings, floats in the
//! fewest digits that read back the same (byte for byte serde_json's text,
//! by this crate's own printer). A NaN or infinite float is refused
//! (`GIONG-E4310`, [`ErrorKind::Unwritable`](crate::ErrorKind)) where
//! serde_json writes `null`.
//!
//! [`Value`](crate::Value), [`Map`](crate::Map) and
//! [`Number`](crate::Number) implement `Serialize` and `Deserialize`, so
//! they work as fields of your types too. A [`Number`](crate::Number) kept
//! as text is written here digit for digit; to other serde formats it is
//! sent as a string of its text. Read through serde, a number that is not a
//! 64-bit integer becomes the nearest `f64`: use [`parse`](crate::parse)
//! to keep its text.

mod de;
mod ser;
mod value;

use ::serde::{de::Deserialize, ser::Serialize};

use crate::parse::Parser;
use crate::{Error, Options};

/// Reads `text`, which must hold exactly one JSON value, as a `T`.
pub fn from_str<'de, T: Deserialize<'de>>(text: &'de str) -> Result<T, Error> {
    de::from_parser(Parser::new(text.as_bytes(), Options::default(), Some(text)))
}

/// Reads UTF-8 bytes, such as a request body, which must hold exactly one
/// JSON value, as a `T`.
pub fn from_slice<'de, T: Deserialize<'de>>(bytes: &'de [u8]) -> Result<T, Error> {
    de::from_parser(de::parser(bytes, &Options::default()))
}

/// [`from_slice`] with other limits, or repeated keys allowed.
///
/// ```
/// use giong_json::Options;
/// use std::collections::BTreeMap;
///
/// let body = br#"{"a": 1, "a": 2}"#;
/// assert!(giong_json::serde::from_slice::<BTreeMap<String, u32>>(body).is_err());
/// let m: BTreeMap<String, u32> =
///     giong_json::serde::from_slice_with(body, &Options::new().allow_duplicate_keys(true))?;
/// assert_eq!(m["a"], 2);
/// # Ok::<(), giong_json::Error>(())
/// ```
pub fn from_slice_with<'de, T: Deserialize<'de>>(
    bytes: &'de [u8],
    options: &Options,
) -> Result<T, Error> {
    de::from_parser(de::parser(bytes, options))
}

/// `value` as compact JSON.
pub fn to_string<T: ?Sized + Serialize>(value: &T) -> Result<String, Error> {
    to_vec(value).map(utf8)
}

/// `value` as JSON indented by two spaces per level.
pub fn to_string_pretty<T: ?Sized + Serialize>(value: &T) -> Result<String, Error> {
    to_vec_pretty(value).map(utf8)
}

/// `value` as compact JSON bytes: the fastest way out, as nothing is
/// checked after writing.
pub fn to_vec<T: ?Sized + Serialize>(value: &T) -> Result<Vec<u8>, Error> {
    let mut out = Vec::with_capacity(128);
    write_to(&mut out, value)?;
    Ok(out)
}

/// `value` as indented JSON bytes.
pub fn to_vec_pretty<T: ?Sized + Serialize>(value: &T) -> Result<Vec<u8>, Error> {
    let mut out = Vec::with_capacity(256);
    value.serialize(&mut ser::Ser::<true>::new(&mut out))?;
    Ok(out)
}

/// Appends `value` as compact JSON to `out`, such as a response body. On an
/// error, `out` holds what was written before it.
pub fn write_to<T: ?Sized + Serialize>(out: &mut Vec<u8>, value: &T) -> Result<(), Error> {
    value.serialize(&mut ser::Ser::<false>::new(out))
}

/// The writer's output as a `String`. It writes only `str`s and ASCII, so
/// this never fails; the check is one pass over the bytes, which `to_vec`
/// skips.
fn utf8(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).expect("the writer writes UTF-8")
}
