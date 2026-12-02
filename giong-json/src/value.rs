//! The JSON value tree.

use std::borrow::Cow;
use std::fmt;

use crate::{Map, Number};

/// Any JSON value.
#[derive(Clone, PartialEq, Default)]
pub enum Value {
    /// `null`.
    #[default]
    Null,
    /// `true` or `false`.
    Bool(bool),
    /// A number.
    Number(Number),
    /// A string.
    String(String),
    /// An array.
    Array(Vec<Value>),
    /// An object.
    Object(Map),
}

static NULL: Value = Value::Null;

impl Value {
    /// Whether it is `null`.
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    /// Whether it is `true` or `false`.
    pub fn is_boolean(&self) -> bool {
        matches!(self, Value::Bool(_))
    }

    /// Whether it is a number.
    pub fn is_number(&self) -> bool {
        matches!(self, Value::Number(_))
    }

    /// Whether it is a string.
    pub fn is_string(&self) -> bool {
        matches!(self, Value::String(_))
    }

    /// Whether it is an array.
    pub fn is_array(&self) -> bool {
        matches!(self, Value::Array(_))
    }

    /// Whether it is an object.
    pub fn is_object(&self) -> bool {
        matches!(self, Value::Object(_))
    }

    /// Whether it is an integer that fits in `u64`.
    pub fn is_u64(&self) -> bool {
        matches!(self, Value::Number(n) if n.is_u64())
    }

    /// Whether it is an integer that fits in `i64`.
    pub fn is_i64(&self) -> bool {
        matches!(self, Value::Number(n) if n.is_i64())
    }

    /// Whether it is a number that is not an integer fitting 64 bits.
    pub fn is_f64(&self) -> bool {
        matches!(self, Value::Number(n) if n.is_f64())
    }

    /// The boolean, if it is one.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// The number, if it is one.
    pub fn as_number(&self) -> Option<&Number> {
        match self {
            Value::Number(n) => Some(n),
            _ => None,
        }
    }

    /// The integer, if it is one from 0 to `u64::MAX`.
    pub fn as_u64(&self) -> Option<u64> {
        self.as_number()?.as_u64()
    }

    /// The integer, if it is one from `i64::MIN` to `i64::MAX`.
    pub fn as_i64(&self) -> Option<i64> {
        self.as_number()?.as_i64()
    }

    /// The number as the nearest `f64`, if it is a number.
    pub fn as_f64(&self) -> Option<f64> {
        Some(self.as_number()?.as_f64())
    }

    /// The string, if it is one.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }

    /// The array, if it is one.
    pub fn as_array(&self) -> Option<&Vec<Value>> {
        match self {
            Value::Array(a) => Some(a),
            _ => None,
        }
    }

    /// The array, to change, if it is one.
    pub fn as_array_mut(&mut self) -> Option<&mut Vec<Value>> {
        match self {
            Value::Array(a) => Some(a),
            _ => None,
        }
    }

    /// The object, if it is one.
    pub fn as_object(&self) -> Option<&Map> {
        match self {
            Value::Object(m) => Some(m),
            _ => None,
        }
    }

    /// The object, to change, if it is one.
    pub fn as_object_mut(&mut self) -> Option<&mut Map> {
        match self {
            Value::Object(m) => Some(m),
            _ => None,
        }
    }

    /// The value of a key of an object (`v.get("name")`) or an item of an
    /// array (`v.get(0)`); `None` if there is none or it is neither.
    pub fn get<I: Key>(&self, key: I) -> Option<&Value> {
        key.get(self)
    }

    /// [`get`](Value::get), to change the value.
    pub fn get_mut<I: Key>(&mut self, key: I) -> Option<&mut Value> {
        key.get_mut(self)
    }

    /// Takes the value out, leaving `null`.
    pub fn take(&mut self) -> Value {
        std::mem::take(self)
    }

    /// The value at a JSON Pointer (RFC 6901), such as `"/items/0/name"`;
    /// `""` is the value itself.
    pub fn pointer(&self, pointer: &str) -> Option<&Value> {
        if pointer.is_empty() {
            return Some(self);
        }
        let rest = pointer.strip_prefix('/')?;
        let mut v = self;
        for token in rest.split('/') {
            let token = unescape_token(token);
            v = match v {
                Value::Object(m) => m.get(&token)?,
                Value::Array(a) => a.get(array_index(&token)?)?,
                _ => return None,
            };
        }
        Some(v)
    }

    /// [`pointer`](Value::pointer), to change the value.
    pub fn pointer_mut(&mut self, pointer: &str) -> Option<&mut Value> {
        if pointer.is_empty() {
            return Some(self);
        }
        let rest = pointer.strip_prefix('/')?;
        let mut v = self;
        for token in rest.split('/') {
            let token = unescape_token(token);
            v = match v {
                Value::Object(m) => m.get_mut(&token)?,
                Value::Array(a) => a.get_mut(array_index(&token)?)?,
                _ => return None,
            };
        }
        Some(v)
    }
}

fn unescape_token(token: &str) -> Cow<'_, str> {
    if token.contains('~') {
        Cow::Owned(token.replace("~1", "/").replace("~0", "~"))
    } else {
        Cow::Borrowed(token)
    }
}

/// An array index as RFC 6901 writes it: digits, no leading zero.
fn array_index(token: &str) -> Option<usize> {
    if token.is_empty()
        || (token.len() > 1 && token.starts_with('0'))
        || !token.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    token.parse().ok()
}

/// What can pick a part of a [`Value`]: a key (`&str`, `String`) for
/// objects or an index (`usize`) for arrays.
pub trait Key: private::Sealed {
    #[doc(hidden)]
    fn get(self, v: &Value) -> Option<&Value>;
    #[doc(hidden)]
    fn get_mut(self, v: &mut Value) -> Option<&mut Value>;
    #[doc(hidden)]
    fn index_or_insert(self, v: &mut Value) -> &mut Value;
}

mod private {
    pub trait Sealed {}
    impl Sealed for usize {}
    impl Sealed for &str {}
    impl Sealed for &String {}
    impl Sealed for String {}
}

impl Key for usize {
    fn get(self, v: &Value) -> Option<&Value> {
        v.as_array()?.get(self)
    }

    fn get_mut(self, v: &mut Value) -> Option<&mut Value> {
        v.as_array_mut()?.get_mut(self)
    }

    fn index_or_insert(self, v: &mut Value) -> &mut Value {
        match v {
            Value::Array(a) => {
                let len = a.len();
                a.get_mut(self).unwrap_or_else(|| {
                    panic!("index {self} is out of range for a JSON array of length {len}")
                })
            }
            other => panic!("cannot index a JSON {} with the number {self}", kind(other)),
        }
    }
}

impl Key for &str {
    fn get(self, v: &Value) -> Option<&Value> {
        v.as_object()?.get(self)
    }

    fn get_mut(self, v: &mut Value) -> Option<&mut Value> {
        v.as_object_mut()?.get_mut(self)
    }

    fn index_or_insert(self, v: &mut Value) -> &mut Value {
        if v.is_null() {
            *v = Value::Object(Map::new());
        }
        match v {
            Value::Object(m) => m.entry(self).or_insert(Value::Null),
            other => panic!("cannot index a JSON {} with the key {self:?}", kind(other)),
        }
    }
}

impl Key for &String {
    fn get(self, v: &Value) -> Option<&Value> {
        Key::get(self.as_str(), v)
    }

    fn get_mut(self, v: &mut Value) -> Option<&mut Value> {
        Key::get_mut(self.as_str(), v)
    }

    fn index_or_insert(self, v: &mut Value) -> &mut Value {
        Key::index_or_insert(self.as_str(), v)
    }
}

impl Key for String {
    fn get(self, v: &Value) -> Option<&Value> {
        Key::get(self.as_str(), v)
    }

    fn get_mut(self, v: &mut Value) -> Option<&mut Value> {
        Key::get_mut(self.as_str(), v)
    }

    fn index_or_insert(self, v: &mut Value) -> &mut Value {
        Key::index_or_insert(self.as_str(), v)
    }
}

fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// `v["key"]` and `v[0]`: the part, or `null` if there is none, so lookups
/// chain (`v["a"]["b"][2]`) without checks.
impl<I: Key> std::ops::Index<I> for Value {
    type Output = Value;

    fn index(&self, key: I) -> &Value {
        key.get(self).unwrap_or(&NULL)
    }
}

/// `v["key"] = ...` sets a key, turning `null` into an object first;
/// `v[0] = ...` sets an item. Panics on a value of another kind, or an
/// index past the end of the array.
impl<I: Key> std::ops::IndexMut<I> for Value {
    fn index_mut(&mut self, key: I) -> &mut Value {
        key.index_or_insert(self)
    }
}

/// Compact JSON; `{:#}` writes it indented by two spaces.
impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = if f.alternate() {
            crate::to_string_pretty(self)
        } else {
            crate::to_string(self)
        };
        f.write_str(&s)
    }
}

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => f.write_str("Null"),
            Value::Bool(b) => write!(f, "Bool({b})"),
            Value::Number(n) => write!(f, "Number({n})"),
            Value::String(s) => write!(f, "String({s:?})"),
            Value::Array(a) => {
                f.write_str("Array ")?;
                f.debug_list().entries(a).finish()
            }
            Value::Object(m) => {
                f.write_str("Object ")?;
                fmt::Debug::fmt(m, f)
            }
        }
    }
}

impl std::str::FromStr for Value {
    type Err = crate::Error;

    /// [`parse`](crate::parse) with the default limits.
    fn from_str(s: &str) -> Result<Value, crate::Error> {
        crate::parse(s)
    }
}

// Conversions.

impl From<bool> for Value {
    fn from(b: bool) -> Value {
        Value::Bool(b)
    }
}

impl From<Number> for Value {
    fn from(n: Number) -> Value {
        Value::Number(n)
    }
}

macro_rules! from_integer {
    ($($t:ty)*) => {$(
        impl From<$t> for Value {
            fn from(n: $t) -> Value {
                Value::Number(Number::from(n))
            }
        }
    )*};
}
from_integer!(u8 u16 u32 u64 usize i8 i16 i32 i64 isize);

/// NaN and the infinities, which JSON cannot write, become `null`.
impl From<f64> for Value {
    fn from(f: f64) -> Value {
        Number::from_f64(f).map_or(Value::Null, Value::Number)
    }
}

/// NaN and the infinities, which JSON cannot write, become `null`.
impl From<f32> for Value {
    fn from(f: f32) -> Value {
        // Through its shortest decimal form, so 0.1f32 stays 0.1, not
        // 0.10000000149011612.
        let shortest: f64 = f.to_string().parse().unwrap_or(f64::NAN);
        Value::from(if f.is_finite() { shortest } else { f64::NAN })
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Value {
        Value::String(s.to_owned())
    }
}

impl From<String> for Value {
    fn from(s: String) -> Value {
        Value::String(s)
    }
}

impl From<&String> for Value {
    fn from(s: &String) -> Value {
        Value::String(s.clone())
    }
}

impl From<Cow<'_, str>> for Value {
    fn from(s: Cow<'_, str>) -> Value {
        Value::String(s.into_owned())
    }
}

impl From<char> for Value {
    fn from(c: char) -> Value {
        Value::String(c.to_string())
    }
}

impl From<Map> for Value {
    fn from(m: Map) -> Value {
        Value::Object(m)
    }
}

impl From<()> for Value {
    fn from(_: ()) -> Value {
        Value::Null
    }
}

impl From<&Value> for Value {
    fn from(v: &Value) -> Value {
        v.clone()
    }
}

impl<T: Into<Value>> From<Vec<T>> for Value {
    fn from(v: Vec<T>) -> Value {
        Value::Array(v.into_iter().map(Into::into).collect())
    }
}

impl<T: Clone + Into<Value>> From<&[T]> for Value {
    fn from(v: &[T]) -> Value {
        Value::Array(v.iter().cloned().map(Into::into).collect())
    }
}

impl<T: Clone + Into<Value>, const LEN: usize> From<[T; LEN]> for Value {
    fn from(v: [T; LEN]) -> Value {
        Value::Array(v.into_iter().map(Into::into).collect())
    }
}

/// `None` becomes `null`.
impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(v: Option<T>) -> Value {
        v.map_or(Value::Null, Into::into)
    }
}

impl<T: Into<Value>> FromIterator<T> for Value {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Value {
        Value::Array(iter.into_iter().map(Into::into).collect())
    }
}

// Comparisons with plain Rust values, so `v["ok"] == true` and
// `v["name"] == "x"` read naturally.

impl PartialEq<str> for Value {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == Some(other)
    }
}

impl PartialEq<&str> for Value {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == Some(*other)
    }
}

impl PartialEq<String> for Value {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == Some(other.as_str())
    }
}

impl PartialEq<Value> for str {
    fn eq(&self, other: &Value) -> bool {
        other == self
    }
}

impl PartialEq<Value> for &str {
    fn eq(&self, other: &Value) -> bool {
        other == self
    }
}

impl PartialEq<Value> for String {
    fn eq(&self, other: &Value) -> bool {
        other == self
    }
}

impl PartialEq<bool> for Value {
    fn eq(&self, other: &bool) -> bool {
        self.as_bool() == Some(*other)
    }
}

impl PartialEq<Value> for bool {
    fn eq(&self, other: &Value) -> bool {
        other == self
    }
}

macro_rules! eq_integer {
    ($($t:ty)*) => {$(
        impl PartialEq<$t> for Value {
            fn eq(&self, other: &$t) -> bool {
                match self {
                    Value::Number(n) => *n == Number::from(*other),
                    _ => false,
                }
            }
        }

        impl PartialEq<Value> for $t {
            fn eq(&self, other: &Value) -> bool {
                other == self
            }
        }
    )*};
}
eq_integer!(u8 u16 u32 u64 usize i8 i16 i32 i64 isize);

impl PartialEq<f64> for Value {
    fn eq(&self, other: &f64) -> bool {
        match self {
            Value::Number(n) => n.is_f64() && n.as_f64() == *other,
            _ => false,
        }
    }
}

impl PartialEq<Value> for f64 {
    fn eq(&self, other: &Value) -> bool {
        other == self
    }
}

impl Value {
    /// The number of bytes the value takes as compact JSON, without
    /// writing it.
    pub fn compact_len(&self) -> usize {
        match self {
            Value::Null => 4,
            Value::Bool(true) => 4,
            Value::Bool(false) => 5,
            Value::Number(n) => match n.as_str() {
                Some(t) => t.len(),
                None => n.to_string().len(),
            },
            Value::String(s) => crate::write::quoted_len(s),
            Value::Array(a) => {
                2 + a.len().saturating_sub(1) + a.iter().map(Value::compact_len).sum::<usize>()
            }
            Value::Object(m) => {
                2 + m.len().saturating_sub(1)
                    + m.iter()
                        .map(|(k, v)| crate::write::quoted_len(k) + 1 + v.compact_len())
                        .sum::<usize>()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexing_reads_null_for_what_is_missing_and_sets_through_null() {
        let mut v = Value::Null;
        v["a"]["b"] = Value::from(1);
        v["list"] = Value::from(vec![1, 2, 3]);
        v["list"][1] = Value::from("two");
        assert_eq!(v["a"]["b"], 1);
        assert_eq!(v["list"][1], "two");
        assert!(v["missing"]["deeper"][7].is_null());
        assert_eq!(v.get("list").and_then(|l| l.get(2)), Some(&Value::from(3)));
        assert_eq!(v.pointer("/list/1"), Some(&Value::from("two")));
        assert_eq!(v.pointer("/list/01"), None);
        *v.pointer_mut("/a/b").unwrap() = Value::from(true);
        assert_eq!(v["a"]["b"], true);
    }

    #[test]
    #[should_panic(expected = "cannot index a JSON number")]
    fn setting_a_key_on_a_number_panics() {
        let mut v = Value::from(1);
        v["a"] = Value::Null;
    }

    #[test]
    fn conversions_and_comparisons() {
        assert_eq!(Value::from(f64::NAN), Value::Null);
        assert_eq!(Value::from(0.1f32), Value::from(0.1f64));
        assert_eq!(Value::from(Some("x")), "x");
        assert_eq!(Value::from(None::<u8>), Value::Null);
        assert_eq!(Value::from(-3i32), -3i64);
        assert_eq!(Value::from(2.5), 2.5);
        assert_ne!(Value::from(2), 2.0);
        assert_eq!("x", Value::from("x"));
        let v: Value = (1..4).collect();
        assert_eq!(v, Value::from(vec![1, 2, 3]));
    }

    #[test]
    fn compact_len_is_the_written_length() {
        let v: Value =
            crate::parse(r#"{"a":[1,-2,3.5e-7,"é\n\"",null,true,false],"b":{}}"#).unwrap();
        assert_eq!(v.compact_len(), crate::to_string(&v).len());
    }
}
