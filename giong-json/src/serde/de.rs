//! Reading JSON text into any `Deserialize` type, as strictly as
//! [`parse`](crate::parse) reads it, with no `Value` in between.

use std::borrow::Cow;
use std::collections::HashSet;

use ::serde::de::{self, DeserializeSeed, Expected, IntoDeserializer, Unexpected, Visitor};

use crate::map::SCAN;
use crate::parse::{Num, Parser};
use crate::{Error, ErrorKind, Options};

/// Reads one document: the value, then nothing but white space.
pub(crate) fn from_parser<'de, T: de::Deserialize<'de>>(p: Parser<'de>) -> Result<T, Error> {
    if p.input.len() > p.opts.max_bytes {
        let at = p.opts.max_bytes;
        return Err(p.err_at(ErrorKind::TooLarge, "the text is longer than the limit", at));
    }
    let mut de = Deserializer {
        p,
        scratch: String::new(),
        depth: 0,
        key_at: 0,
    };
    let value = T::deserialize(&mut de).map_err(|e| de.place(e))?;
    de.p.end()?;
    Ok(value)
}

pub(crate) struct Deserializer<'de> {
    p: Parser<'de>,
    /// A string with escapes, decoded.
    scratch: String,
    /// Arrays and objects open around the value being read.
    depth: usize,
    /// Where the last key read starts: a repeated key's error points there.
    key_at: usize,
}

/// A string as read: borrowed from the input, or decoded into the scratch
/// buffer.
enum Str<'de, 's> {
    Input(&'de str),
    Scratch(&'s str),
}

impl<'de> Deserializer<'de> {
    /// Places an error raised by a `Deserialize` impl where reading
    /// stopped, or a repeated key at the key.
    #[cold]
    fn place(&self, e: Error) -> Error {
        self.at::<()>(self.p.pos, Err(e)).unwrap_err()
    }

    fn peek(&mut self) -> Option<u8> {
        self.p.skip_ws();
        self.p.peek()
    }

    /// Places an error raised for the value that starts at `at` (by the
    /// visitor, or by the type for a whole object) at that value.
    /// A repeated key (raised by a derived impl for a struct field) is
    /// placed at the key instead.
    fn at<T>(&self, at: usize, r: Result<T, Error>) -> Result<T, Error> {
        r.map_err(|e| {
            let at = if e.kind() == ErrorKind::DuplicateKey {
                self.key_at
            } else {
                at
            };
            e.place(self.p.input, at)
        })
    }

    /// A string; `pos` is at its opening quote.
    fn str(&mut self) -> Result<Str<'de, '_>, Error> {
        Ok(match self.p.string_parts(&mut self.scratch)? {
            Some(s) => Str::Input(s),
            None => Str::Scratch(&self.scratch),
        })
    }

    fn visit_str<V: Visitor<'de>>(&mut self, v: V) -> Result<V::Value, Error> {
        let at = self.p.pos;
        let r = match self.str()? {
            Str::Input(s) => v.visit_borrowed_str(s),
            Str::Scratch(s) => v.visit_str(s),
        };
        self.at(at, r)
    }

    /// A number; `pos` is at its first character. Text that is not a
    /// 64-bit integer is read as the nearest `f64`.
    fn visit_number<V: Visitor<'de>>(&mut self, v: V) -> Result<V::Value, Error> {
        let at = self.p.pos;
        let r = match self.p.scan_number::<true>()? {
            Num::Pos(n) => v.visit_u64(n),
            Num::Neg(n) => v.visit_i64(n),
            Num::Float(f) => v.visit_f64(f),
            Num::Text(t) => self.float(t).and_then(|f| v.visit_f64(f)),
        };
        self.at(at, r)
    }

    /// `true`, `false` or `null`, given to `visit`.
    fn visit_literal<T>(
        &mut self,
        word: &'static [u8],
        visit: impl FnOnce() -> Result<T, Error>,
    ) -> Result<T, Error> {
        let at = self.p.pos;
        self.p.literal(word)?;
        self.at(at, visit())
    }

    fn float(&self, text: &str) -> Result<f64, Error> {
        // Valid JSON number text, which Rust reads, correctly rounded.
        let f: f64 = text.parse().unwrap_or(f64::NAN);
        if f.is_finite() {
            Ok(f)
        } else {
            Err(Error::unplaced(
                ErrorKind::Mismatch,
                "a number is too large for an f64",
            ))
        }
    }

    /// One level deeper, for an array or object whose bracket is at `pos`.
    fn enter(&mut self) -> Result<(), Error> {
        self.p.deeper(self.depth)?;
        self.depth += 1;
        self.p.pos += 1;
        Ok(())
    }

    /// The `]` that ends an array whose items the visitor took.
    fn end_seq(&mut self) -> Result<(), Error> {
        match self.peek() {
            Some(b']') => {
                self.p.pos += 1;
                Ok(())
            }
            Some(b',') => Err(self.p.err(
                ErrorKind::Mismatch,
                "the array has more items than the type takes",
            )),
            None => Err(self.p.err(ErrorKind::Truncated, "an array is not closed")),
            Some(_) => Err(self
                .p
                .err(ErrorKind::Syntax, "expected `,` or `]` after an array item")),
        }
    }

    /// The `}` that ends an object whose members the visitor took.
    fn end_map(&mut self) -> Result<(), Error> {
        match self.peek() {
            Some(b'}') => {
                self.p.pos += 1;
                Ok(())
            }
            Some(b',') => Err(self.p.err(
                ErrorKind::Mismatch,
                "the object has more members than the type takes",
            )),
            None => Err(self.p.err(ErrorKind::Truncated, "an object is not closed")),
            Some(_) => Err(self.p.err(
                ErrorKind::Syntax,
                "expected `,` or `}` after an object's value",
            )),
        }
    }

    fn seq<V: Visitor<'de>>(&mut self, v: V) -> Result<V::Value, Error> {
        let at = self.p.pos;
        self.enter()?;
        let value = v.visit_seq(Seq {
            de: self,
            first: true,
        });
        self.depth -= 1;
        let value = self.at(at, value)?;
        self.end_seq()?;
        Ok(value)
    }

    /// `repeats`: whether this reader refuses repeated keys itself (maps),
    /// or leaves it to the type (structs, whose derived impls refuse a
    /// repeated field).
    fn map<V: Visitor<'de>>(&mut self, v: V, repeats: bool) -> Result<V::Value, Error> {
        let at = self.p.pos;
        self.enter()?;
        let check = repeats && !self.p.opts.allow_duplicate_keys;
        let value = v.visit_map(Map {
            de: self,
            first: true,
            seen: check.then(Seen::default),
        });
        self.depth -= 1;
        let value = self.at(at, value)?;
        self.end_map()?;
        Ok(value)
    }

    /// The error for a value of the wrong type, naming what is there.
    #[cold]
    fn wrong_type(&mut self, expected: &dyn Expected) -> Error {
        let what = match self.peek() {
            Some(b'n') => Unexpected::Unit,
            Some(b't') => Unexpected::Bool(true),
            Some(b'f') => Unexpected::Bool(false),
            Some(b'"') => {
                let at = self.p.pos;
                let e = match self.str() {
                    Ok(Str::Input(s) | Str::Scratch(s)) => {
                        de::Error::invalid_type(Unexpected::Str(s), expected)
                    }
                    Err(e) => e,
                };
                return self.p_err_at(e, at);
            }
            Some(b'-' | b'0'..=b'9') => {
                let at = self.p.pos;
                let e = match self.p.number_raw() {
                    Ok(Num::Pos(n)) => de::Error::invalid_type(Unexpected::Unsigned(n), expected),
                    Ok(Num::Neg(n)) => de::Error::invalid_type(Unexpected::Signed(n), expected),
                    Ok(Num::Float(f)) => de::Error::invalid_type(Unexpected::Float(f), expected),
                    Ok(Num::Text(t)) => {
                        let f = t.parse().unwrap_or(f64::NAN);
                        de::Error::invalid_type(Unexpected::Float(f), expected)
                    }
                    Err(e) => e,
                };
                return self.p_err_at(e, at);
            }
            Some(b'[') => Unexpected::Seq,
            Some(b'{') => Unexpected::Map,
            _ => return self.p.not_a_value(self.depth == 0),
        };
        <Error as de::Error>::invalid_type(what, expected).place(self.p.input, self.p.pos)
    }

    fn p_err_at(&self, e: Error, at: usize) -> Error {
        e.place(self.p.input, at)
    }

    /// Reads a value of any type and drops it, as strictly as any other.
    fn skip(&mut self) -> Result<(), Error> {
        match self.peek() {
            Some(b'n') => self.p.literal(b"null"),
            Some(b't') => self.p.literal(b"true"),
            Some(b'f') => self.p.literal(b"false"),
            Some(b'"') => self.str().map(drop),
            Some(b'-' | b'0'..=b'9') => self.p.number_raw().map(drop),
            Some(b'[') => self.seq(Skip),
            Some(b'{') => self.map(Skip, true),
            _ => Err(self.p.not_a_value(self.depth == 0)),
        }
    }
}

/// A visitor that skips what it is given.
struct Skip;

impl<'de> Visitor<'de> for Skip {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("any value")
    }

    fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while seq.next_element::<de::IgnoredAny>()?.is_some() {}
        Ok(())
    }

    fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        while map
            .next_entry::<de::IgnoredAny, de::IgnoredAny>()?
            .is_some()
        {}
        Ok(())
    }
}

macro_rules! numbers {
    ($($method:ident)*) => {$(
        fn $method<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
            match self.peek() {
                Some(b'-' | b'0'..=b'9') => self.visit_number(v),
                _ => Err(self.wrong_type(&v)),
            }
        }
    )*};
}

impl<'de> de::Deserializer<'de> for &mut Deserializer<'de> {
    type Error = Error;

    fn deserialize_any<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        match self.peek() {
            Some(b'n') => self.visit_literal(b"null", || v.visit_unit()),
            Some(b't') => self.visit_literal(b"true", || v.visit_bool(true)),
            Some(b'f') => self.visit_literal(b"false", || v.visit_bool(false)),
            Some(b'"') => self.visit_str(v),
            Some(b'-' | b'0'..=b'9') => self.visit_number(v),
            Some(b'[') => self.seq(v),
            Some(b'{') => self.map(v, true),
            _ => Err(self.p.not_a_value(self.depth == 0)),
        }
    }

    fn deserialize_bool<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        match self.peek() {
            Some(b't') => self.visit_literal(b"true", || v.visit_bool(true)),
            Some(b'f') => self.visit_literal(b"false", || v.visit_bool(false)),
            _ => Err(self.wrong_type(&v)),
        }
    }

    numbers!(
        deserialize_i8 deserialize_i16 deserialize_i32 deserialize_i64
        deserialize_u8 deserialize_u16 deserialize_u32 deserialize_u64
        deserialize_f32 deserialize_f64
    );

    fn deserialize_i128<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        match self.peek() {
            Some(b'-' | b'0'..=b'9') => {
                let at = self.p.pos;
                let r = match self.p.number_raw()? {
                    Num::Pos(n) => v.visit_u64(n),
                    Num::Neg(n) => v.visit_i64(n),
                    Num::Float(f) => v.visit_f64(f),
                    Num::Text(t) => match t.parse::<i128>() {
                        Ok(n) => v.visit_i128(n),
                        Err(_) => self.float(t).and_then(|f| v.visit_f64(f)),
                    },
                };
                self.at(at, r)
            }
            _ => Err(self.wrong_type(&v)),
        }
    }

    fn deserialize_u128<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        match self.peek() {
            Some(b'-' | b'0'..=b'9') => {
                let at = self.p.pos;
                let r = match self.p.number_raw()? {
                    Num::Pos(n) => v.visit_u64(n),
                    Num::Neg(n) => v.visit_i64(n),
                    Num::Float(f) => v.visit_f64(f),
                    Num::Text(t) => match t.parse::<u128>() {
                        Ok(n) => v.visit_u128(n),
                        Err(_) => self.float(t).and_then(|f| v.visit_f64(f)),
                    },
                };
                self.at(at, r)
            }
            _ => Err(self.wrong_type(&v)),
        }
    }

    fn deserialize_char<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        self.deserialize_str(v)
    }

    fn deserialize_str<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        match self.peek() {
            Some(b'"') => self.visit_str(v),
            _ => Err(self.wrong_type(&v)),
        }
    }

    fn deserialize_string<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        self.deserialize_str(v)
    }

    /// A string's UTF-8 bytes, or an array of numbers.
    fn deserialize_bytes<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        match self.peek() {
            Some(b'"') => {
                let at = self.p.pos;
                let r = match self.str()? {
                    Str::Input(s) => v.visit_borrowed_bytes(s.as_bytes()),
                    Str::Scratch(s) => v.visit_bytes(s.as_bytes()),
                };
                self.at(at, r)
            }
            Some(b'[') => self.seq(v),
            _ => Err(self.wrong_type(&v)),
        }
    }

    fn deserialize_byte_buf<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        self.deserialize_bytes(v)
    }

    fn deserialize_option<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        match self.peek() {
            Some(b'n') => self.visit_literal(b"null", || v.visit_none()),
            _ => v.visit_some(self),
        }
    }

    fn deserialize_unit<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        match self.peek() {
            Some(b'n') => self.visit_literal(b"null", || v.visit_unit()),
            _ => Err(self.wrong_type(&v)),
        }
    }

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        v: V,
    ) -> Result<V::Value, Error> {
        self.deserialize_unit(v)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        v: V,
    ) -> Result<V::Value, Error> {
        v.visit_newtype_struct(self)
    }

    fn deserialize_seq<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        match self.peek() {
            Some(b'[') => self.seq(v),
            _ => Err(self.wrong_type(&v)),
        }
    }

    fn deserialize_tuple<V: Visitor<'de>>(self, _len: usize, v: V) -> Result<V::Value, Error> {
        self.deserialize_seq(v)
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _len: usize,
        v: V,
    ) -> Result<V::Value, Error> {
        self.deserialize_seq(v)
    }

    fn deserialize_map<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        match self.peek() {
            Some(b'{') => self.map(v, true),
            _ => Err(self.wrong_type(&v)),
        }
    }

    /// An object only: unlike serde_json, an array is not read as a
    /// struct's fields in order.
    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        v: V,
    ) -> Result<V::Value, Error> {
        match self.peek() {
            Some(b'{') => self.map(v, false),
            _ => Err(self.wrong_type(&v)),
        }
    }

    /// `"Variant"` for a unit variant, `{"Variant": value}` for the others.
    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        v: V,
    ) -> Result<V::Value, Error> {
        match self.peek() {
            Some(b'"') => {
                let at = self.p.pos;
                let r = v.visit_enum(UnitOnly { de: self });
                self.at(at, r)
            }
            Some(b'{') => {
                let at = self.p.pos;
                self.enter()?;
                let value = v.visit_enum(Variant { de: self });
                self.depth -= 1;
                let value = self.at(at, value)?;
                match self.peek() {
                    Some(b'}') => {
                        self.p.pos += 1;
                        Ok(value)
                    }
                    Some(b',') => Err(self.p.err(
                        ErrorKind::Mismatch,
                        "an enum variant is an object with one key, and this one has more",
                    )),
                    None => Err(self.p.err(ErrorKind::Truncated, "an object is not closed")),
                    Some(_) => Err(self.p.err(
                        ErrorKind::Syntax,
                        "expected `,` or `}` after an object's value",
                    )),
                }
            }
            _ => Err(self.wrong_type(&v)),
        }
    }

    fn deserialize_identifier<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        self.deserialize_str(v)
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        self.skip()?;
        v.visit_unit()
    }
}

struct Seq<'a, 'de> {
    de: &'a mut Deserializer<'de>,
    first: bool,
}

impl<'de> de::SeqAccess<'de> for Seq<'_, 'de> {
    type Error = Error;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Error> {
        let de = &mut *self.de;
        match de.peek() {
            Some(b']') => return Ok(None),
            Some(b',') if !self.first => {
                de.p.pos += 1;
                if de.peek() == Some(b']') {
                    return Err(de
                        .p
                        .err(ErrorKind::Syntax, "a comma is followed by no item"));
                }
            }
            _ if self.first => {}
            None => return Err(de.p.err(ErrorKind::Truncated, "an array is not closed")),
            Some(_) => {
                return Err(de
                    .p
                    .err(ErrorKind::Syntax, "expected `,` or `]` after an array item"));
            }
        }
        self.first = false;
        seed.deserialize(&mut *de).map(Some)
    }
}

/// The keys of an object read so far, to refuse a repeat: a list for the
/// first few, then a set.
#[derive(Default)]
struct Seen<'de> {
    keys: Vec<Cow<'de, str>>,
    set: HashSet<Cow<'de, str>>,
}

impl<'de> Seen<'de> {
    /// Adds a key; false if it was there already.
    fn add(&mut self, key: Cow<'de, str>) -> bool {
        if self.keys.len() < SCAN {
            if self.keys.contains(&key) {
                return false;
            }
            self.keys.push(key);
            return true;
        }
        if self.set.is_empty() {
            self.set.extend(self.keys.iter().cloned());
        }
        self.set.insert(key)
    }
}

struct Map<'a, 'de> {
    de: &'a mut Deserializer<'de>,
    first: bool,
    seen: Option<Seen<'de>>,
}

impl<'de> de::MapAccess<'de> for Map<'_, 'de> {
    type Error = Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Error> {
        let de = &mut *self.de;
        match de.peek() {
            Some(b'}') => return Ok(None),
            Some(b',') if !self.first => {
                de.p.pos += 1;
                de.p.skip_ws();
            }
            _ if self.first => {}
            None => return Err(de.p.err(ErrorKind::Truncated, "an object is not closed")),
            Some(_) => {
                return Err(de.p.err(
                    ErrorKind::Syntax,
                    "expected `,` or `}` after an object's value",
                ));
            }
        }
        self.first = false;
        de.p.key_start()?;
        let at = de.p.pos;
        de.key_at = at;
        let key = match de.p.string_parts(&mut de.scratch)? {
            Some(s) => Cow::Borrowed(s),
            None => Cow::Owned(de.scratch.clone()),
        };
        if let Some(seen) = &mut self.seen {
            if !seen.add(key.clone()) {
                return Err(de.p.err_at(ErrorKind::DuplicateKey, REPEAT, at));
            }
        }
        de.p.colon()?;
        let input = de.p.input;
        seed.deserialize(Key { key, input, at })
            .map(Some)
            .map_err(|e| e.place(input, at))
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, Error> {
        seed.deserialize(&mut *self.de)
    }
}

const REPEAT: &str = "this key is already in the object";

/// A key: a string, also read as a number or bool for a map with such
/// keys (`HashMap<u32, _>`), as serde_json reads them.
struct Key<'de> {
    key: Cow<'de, str>,
    input: &'de [u8],
    at: usize,
}

impl Key<'_> {
    #[cold]
    fn not_a(&self, what: &'static str) -> Error {
        Error::at(
            ErrorKind::Mismatch,
            format!("the key {:?} is not {what}", self.key),
            self.input,
            self.at,
        )
    }
}

macro_rules! parsed_key {
    ($($method:ident $visit:ident $t:ty, $what:literal;)*) => {$(
        fn $method<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
            match self.key.parse::<$t>() {
                Ok(n) => v.$visit(n),
                Err(_) => Err(self.not_a($what)),
            }
        }
    )*};
}

impl<'de> de::Deserializer<'de> for Key<'de> {
    type Error = Error;

    fn deserialize_any<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        match self.key {
            Cow::Borrowed(s) => v.visit_borrowed_str(s),
            Cow::Owned(s) => v.visit_string(s),
        }
    }

    parsed_key! {
        deserialize_bool visit_bool bool, "true or false";
        deserialize_i8 visit_i8 i8, "an i8";
        deserialize_i16 visit_i16 i16, "an i16";
        deserialize_i32 visit_i32 i32, "an i32";
        deserialize_i64 visit_i64 i64, "an i64";
        deserialize_i128 visit_i128 i128, "an i128";
        deserialize_u8 visit_u8 u8, "a u8";
        deserialize_u16 visit_u16 u16, "a u16";
        deserialize_u32 visit_u32 u32, "a u32";
        deserialize_u64 visit_u64 u64, "a u64";
        deserialize_u128 visit_u128 u128, "a u128";
    }

    fn deserialize_option<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        v.visit_some(self)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        v: V,
    ) -> Result<V::Value, Error> {
        v.visit_newtype_struct(self)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        v: V,
    ) -> Result<V::Value, Error> {
        v.visit_enum(self.key.into_deserializer())
    }

    ::serde::forward_to_deserialize_any! {
        f32 f64 char str string bytes byte_buf unit unit_struct seq tuple
        tuple_struct map struct identifier ignored_any
    }
}

/// An enum written as a string: a unit variant.
struct UnitOnly<'a, 'de> {
    de: &'a mut Deserializer<'de>,
}

impl<'de> de::EnumAccess<'de> for UnitOnly<'_, 'de> {
    type Error = Error;
    type Variant = Self;

    fn variant_seed<V: DeserializeSeed<'de>>(self, seed: V) -> Result<(V::Value, Self), Error> {
        let variant = seed.deserialize(&mut *self.de)?;
        Ok((variant, self))
    }
}

impl<'de> de::VariantAccess<'de> for UnitOnly<'_, 'de> {
    type Error = Error;

    fn unit_variant(self) -> Result<(), Error> {
        Ok(())
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, _seed: T) -> Result<T::Value, Error> {
        Err(de::Error::invalid_type(
            Unexpected::UnitVariant,
            &"a newtype variant, written {\"Variant\": value}",
        ))
    }

    fn tuple_variant<V: Visitor<'de>>(self, _len: usize, _v: V) -> Result<V::Value, Error> {
        Err(de::Error::invalid_type(
            Unexpected::UnitVariant,
            &"a tuple variant, written {\"Variant\": [...]}",
        ))
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        _fields: &'static [&'static str],
        _v: V,
    ) -> Result<V::Value, Error> {
        Err(de::Error::invalid_type(
            Unexpected::UnitVariant,
            &"a struct variant, written {\"Variant\": {...}}",
        ))
    }
}

/// An enum written as `{"Variant": value}`; `{` is read.
struct Variant<'a, 'de> {
    de: &'a mut Deserializer<'de>,
}

impl<'de> de::EnumAccess<'de> for Variant<'_, 'de> {
    type Error = Error;
    type Variant = Self;

    fn variant_seed<V: DeserializeSeed<'de>>(self, seed: V) -> Result<(V::Value, Self), Error> {
        let de = &mut *self.de;
        de.p.skip_ws();
        de.p.key_start()?;
        de.key_at = de.p.pos;
        let variant = seed.deserialize(&mut *de)?;
        de.p.colon()?;
        Ok((variant, self))
    }
}

impl<'de> de::VariantAccess<'de> for Variant<'_, 'de> {
    type Error = Error;

    /// `{"Variant": null}` for a unit variant.
    fn unit_variant(self) -> Result<(), Error> {
        de::Deserialize::deserialize(&mut *self.de)
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, Error> {
        seed.deserialize(&mut *self.de)
    }

    fn tuple_variant<V: Visitor<'de>>(self, _len: usize, v: V) -> Result<V::Value, Error> {
        de::Deserializer::deserialize_seq(&mut *self.de, v)
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        v: V,
    ) -> Result<V::Value, Error> {
        de::Deserializer::deserialize_struct(&mut *self.de, "", fields, v)
    }
}

impl de::Error for Error {
    fn custom<T: std::fmt::Display>(msg: T) -> Error {
        Error::unplaced(ErrorKind::Mismatch, msg.to_string())
    }

    /// `null` is named as JSON names it, not as serde's unit value.
    fn invalid_type(unexpected: Unexpected<'_>, expected: &dyn Expected) -> Error {
        match unexpected {
            Unexpected::Unit => {
                de::Error::custom(format_args!("invalid type: null, expected {expected}"))
            }
            other => de::Error::custom(format_args!("invalid type: {other}, expected {expected}")),
        }
    }

    fn invalid_value(unexpected: Unexpected<'_>, expected: &dyn Expected) -> Error {
        match unexpected {
            Unexpected::Unit => {
                de::Error::custom(format_args!("invalid value: null, expected {expected}"))
            }
            other => de::Error::custom(format_args!("invalid value: {other}, expected {expected}")),
        }
    }

    fn duplicate_field(field: &'static str) -> Error {
        Error::unplaced(
            ErrorKind::DuplicateKey,
            format!("the field `{field}` is already in the object"),
        )
    }
}

impl ::serde::ser::Error for Error {
    fn custom<T: std::fmt::Display>(msg: T) -> Error {
        Error::unplaced(ErrorKind::Unwritable, msg.to_string())
    }
}

/// The options' reader, for [`from_slice_with`](super::from_slice_with).
pub(crate) fn parser<'de>(bytes: &'de [u8], opts: &Options) -> Parser<'de> {
    let text = (bytes.len() <= opts.max_bytes)
        .then(|| std::str::from_utf8(bytes).ok())
        .flatten();
    Parser::new(bytes, *opts, text)
}
