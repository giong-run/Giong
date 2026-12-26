//! Reads a [`Value`] into any `Deserialize` type and says what is wrong in
//! words an agent can act on: which argument is missing, unknown or of
//! another type, where it is, and which name was probably meant.

use std::fmt;

use giong_json::Value;
use serde::de::value::BorrowedStrDeserializer;
use serde::de::{self, Deserialize, DeserializeSeed, IntoDeserializer, Unexpected, Visitor};

use crate::text::nearest;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum What {
    /// The field's name; `Error::path` is where it should be.
    Missing(&'static str),
    /// `Error::path` ends with the name nobody knows.
    Unknown {
        name: String,
        known: &'static [&'static str],
    },
    /// The field's name, as its type calls it: an alias names its field.
    Duplicate(&'static str),
    /// Of another type, or refused by the type's own check.
    Other(String),
}

/// Why a value cannot be read, and where.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Error {
    pub(crate) what: What,
    /// `a.b[2].c`; empty for the value itself.
    pub(crate) path: String,
}

impl Error {
    fn new(what: What) -> Self {
        Self {
            what,
            path: String::new(),
        }
    }

    pub(crate) fn unknown(name: &str, known: &'static [&'static str]) -> Self {
        Self {
            path: name.to_owned(),
            what: What::Unknown {
                name: name.to_owned(),
                known,
            },
        }
    }

    /// The same error, seen from one step further out.
    fn under(mut self, step: &str) -> Self {
        let dot = if self.path.is_empty() || self.path.starts_with('[') {
            ""
        } else {
            "."
        };
        self.path = format!("{step}{dot}{}", self.path);
        self
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let path = &self.path;
        let within = |name: &str| match path.is_empty() {
            true => name.to_owned(),
            false => format!("{path}.{name}"),
        };
        match &self.what {
            What::Missing(name) => write!(f, "`{}` is missing", within(name)),
            What::Duplicate(name) => write!(f, "`{}` is given twice", within(name)),
            What::Unknown { name, known } => {
                write!(f, "unknown argument `{path}`")?;
                match nearest(name, known.iter().copied()) {
                    Some(near) => {
                        let parent = &path[..path.len() - name.len()];
                        write!(f, ": did you mean `{parent}{near}`?")
                    }
                    None if known.is_empty() => f.write_str(": there are none"),
                    None => write!(f, ": there are `{}`", known.join("`, `")),
                }
            }
            What::Other(why) if path.is_empty() => f.write_str(why),
            What::Other(why) => write!(f, "`{path}`: {why}"),
        }
    }
}

impl std::error::Error for Error {}

impl de::Error for Error {
    fn custom<T: fmt::Display>(why: T) -> Self {
        Self::new(What::Other(why.to_string()))
    }

    fn missing_field(name: &'static str) -> Self {
        Self::new(What::Missing(name))
    }

    fn unknown_field(name: &str, known: &'static [&'static str]) -> Self {
        Self::unknown(name, known)
    }

    fn duplicate_field(name: &'static str) -> Self {
        Self::new(What::Duplicate(name))
    }
}

/// Reads `value` as a `T`.
///
/// A struct takes no names it does not have, whether or not it says
/// `deny_unknown_fields`: serde skips such a field by reading it as
/// `IgnoredAny`, which [`De`] answers with an error.
pub(crate) fn from_value<'de, T: Deserialize<'de>>(value: &'de Value) -> Result<T, Error> {
    T::deserialize(De::new(value))
}

/// A value of a tree, as a serde deserializer.
pub(crate) struct De<'de> {
    value: &'de Value,
    /// The struct field it was found under, and the fields the struct has.
    field: Option<(&'de str, &'static [&'static str])>,
}

impl<'de> De<'de> {
    pub(crate) fn new(value: &'de Value) -> Self {
        Self { value, field: None }
    }

    fn object<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        match self.value {
            Value::Object(m) => visitor.visit_map(Entries {
                left: m.iter(),
                value: None,
                fields: Some(fields),
            }),
            other => Err(de::Error::invalid_type(unexpected(other), &"an object")),
        }
    }
}

fn unexpected(value: &Value) -> Unexpected<'_> {
    match value {
        Value::Null => Unexpected::Other("null"),
        Value::Bool(b) => Unexpected::Bool(*b),
        Value::Number(n) => match (n.as_u64(), n.as_i64()) {
            (Some(n), _) => Unexpected::Unsigned(n),
            (None, Some(n)) => Unexpected::Signed(n),
            (None, None) => Unexpected::Float(n.as_f64()),
        },
        Value::String(s) => Unexpected::Str(s),
        Value::Array(_) => Unexpected::Other("an array"),
        Value::Object(_) => Unexpected::Other("an object"),
    }
}

/// JSON Schema's `integer` takes `3.0` too, and so does a type of integers.
macro_rules! whole_numbers {
    ($($method:ident)*) => {$(
        fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
            match self.value {
                Value::Number(n) if n.as_u64().is_none() && n.as_i64().is_none() => {
                    let n = n.as_f64();
                    // Past this, a float does not say which integer it is.
                    if n.trunc() == n && n.abs() < 9_007_199_254_740_992.0 {
                        return visitor.visit_i64(n as i64);
                    }
                }
                _ => {}
            }
            self.deserialize_any(visitor)
        }
    )*};
}

impl<'de> de::Deserializer<'de> for De<'de> {
    type Error = Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.value {
            Value::Null => visitor.visit_unit(),
            Value::Bool(b) => visitor.visit_bool(*b),
            Value::Number(n) => match (n.as_u64(), n.as_i64()) {
                (Some(n), _) => visitor.visit_u64(n),
                (None, Some(n)) => visitor.visit_i64(n),
                (None, None) if n.as_f64().is_finite() => visitor.visit_f64(n.as_f64()),
                (None, None) => Err(de::Error::custom("the number is too large")),
            },
            Value::String(s) => visitor.visit_borrowed_str(s),
            Value::Array(items) => visitor.visit_seq(Items {
                left: items.iter().enumerate(),
            }),
            Value::Object(m) => visitor.visit_map(Entries {
                left: m.iter(),
                value: None,
                fields: None,
            }),
        }
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        if self.value.is_null() {
            visitor.visit_none()
        } else {
            visitor.visit_some(self)
        }
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        self.object(fields, visitor)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        match self.value {
            Value::String(s) => visitor.visit_enum(BorrowedStrDeserializer::new(s)),
            Value::Object(m) if m.len() == 1 => {
                let (variant, value) = m.iter().next().expect("one entry");
                visitor.visit_enum(Variant { variant, value })
            }
            other => Err(de::Error::invalid_type(
                unexpected(other),
                &"the name of a variant, or an object with one variant",
            )),
        }
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.field {
            // A field declared as `IgnoredAny` is in the list.
            Some((name, known)) if !known.contains(&name) => Err(Error::unknown("", known)),
            _ => visitor.visit_unit(),
        }
    }

    whole_numbers! {
        deserialize_i8 deserialize_i16 deserialize_i32 deserialize_i64 deserialize_i128
        deserialize_u8 deserialize_u16 deserialize_u32 deserialize_u64 deserialize_u128
    }

    serde::forward_to_deserialize_any! {
        bool f32 f64 char str string bytes byte_buf
        unit unit_struct seq tuple tuple_struct map identifier
    }
}

struct Items<'de> {
    left: std::iter::Enumerate<std::slice::Iter<'de, Value>>,
}

impl<'de> de::SeqAccess<'de> for Items<'de> {
    type Error = Error;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Error> {
        let Some((i, value)) = self.left.next() else {
            return Ok(None);
        };
        seed.deserialize(De::new(value))
            .map(Some)
            .map_err(|e| e.under(&format!("[{i}]")))
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.left.len())
    }
}

struct Entries<'de> {
    left: giong_json::map::Iter<'de>,
    value: Option<(&'de str, &'de Value)>,
    /// The fields of the struct the entries are read into.
    fields: Option<&'static [&'static str]>,
}

impl<'de> de::MapAccess<'de> for Entries<'de> {
    type Error = Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Error> {
        let Some((key, value)) = self.left.next() else {
            return Ok(None);
        };
        self.value = Some((key, value));
        seed.deserialize(Key(key)).map(Some)
    }

    fn next_value_seed<T: DeserializeSeed<'de>>(&mut self, seed: T) -> Result<T::Value, Error> {
        let (key, value) = self.value.take().expect("serde asks for a key first");
        let field = self.fields.map(|fields| (key, fields));
        seed.deserialize(De { value, field })
            .map_err(|e| match e.what {
                // From `deserialize_ignored_any`, about this very key.
                What::Unknown { name, known } if name.is_empty() => Error::unknown(key, known),
                _ => e.under(key),
            })
    }
}

/// An object's key: text, or the number or boolean the map's key type wants,
/// since JSON has only text there.
pub(crate) struct Key<'de>(pub(crate) &'de str);

macro_rules! parsed_keys {
    ($($method:ident $visit:ident $ty:ty;)*) => {$(
        fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
            match self.0.parse::<$ty>() {
                Ok(v) => visitor.$visit(v),
                Err(_) => visitor.visit_borrowed_str(self.0),
            }
        }
    )*};
}

impl<'de> de::Deserializer<'de> for Key<'de> {
    type Error = Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        visitor.visit_borrowed_str(self.0)
    }

    parsed_keys! {
        deserialize_i8 visit_i64 i64;
        deserialize_i16 visit_i64 i64;
        deserialize_i32 visit_i64 i64;
        deserialize_i64 visit_i64 i64;
        deserialize_u8 visit_u64 u64;
        deserialize_u16 visit_u64 u64;
        deserialize_u32 visit_u64 u64;
        deserialize_u64 visit_u64 u64;
        deserialize_bool visit_bool bool;
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        visitor.visit_some(self)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_enum(self.0.into_deserializer())
    }

    serde::forward_to_deserialize_any! {
        i128 u128 f32 f64 char str string bytes byte_buf unit unit_struct seq tuple
        tuple_struct map struct identifier ignored_any
    }
}

struct Variant<'de> {
    variant: &'de str,
    value: &'de Value,
}

impl<'de> de::EnumAccess<'de> for Variant<'de> {
    type Error = Error;
    type Variant = Payload<'de>;

    fn variant_seed<T: DeserializeSeed<'de>>(
        self,
        seed: T,
    ) -> Result<(T::Value, Payload<'de>), Error> {
        let variant = seed.deserialize(BorrowedStrDeserializer::new(self.variant))?;
        Ok((variant, Payload(self)))
    }
}

/// What a variant holds.
struct Payload<'de>(Variant<'de>);

impl<'de> Payload<'de> {
    fn read<T>(self, read: impl FnOnce(De<'de>) -> Result<T, Error>) -> Result<T, Error> {
        read(De::new(self.0.value)).map_err(|e| e.under(self.0.variant))
    }
}

impl<'de> de::VariantAccess<'de> for Payload<'de> {
    type Error = Error;

    fn unit_variant(self) -> Result<(), Error> {
        self.read(Deserialize::deserialize)
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, Error> {
        self.read(|de| seed.deserialize(de))
    }

    fn tuple_variant<V: Visitor<'de>>(self, _len: usize, visitor: V) -> Result<V::Value, Error> {
        self.read(|de| de::Deserializer::deserialize_any(de, visitor))
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        self.read(|de| de.object(fields, visitor))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use giong_json::json;
    use serde::Deserialize;

    use super::{from_value, Value};

    #[derive(Debug, Deserialize, PartialEq)]
    #[serde(rename_all = "lowercase")]
    enum Unit {
        Celsius,
        Within { degrees: f64 },
        Pair(u8, u8),
    }

    #[derive(Debug, Deserialize, PartialEq)]
    struct Ask {
        #[serde(alias = "town")]
        city: String,
        #[serde(default)]
        days: Option<u8>,
        #[serde(default)]
        units: Vec<Unit>,
        #[serde(default)]
        nested: Option<Box<Ask>>,
        #[serde(default)]
        by_day: BTreeMap<u32, bool>,
    }

    fn wrong(value: Value) -> String {
        from_value::<Ask>(&value).unwrap_err().to_string()
    }

    #[test]
    fn a_value_becomes_the_type() {
        let ask: Ask = from_value(&json!({
            "town": "Hanoi",
            "days": 3.0,
            "units": ["celsius", { "within": { "degrees": 2 } }, { "pair": [1, 2] }],
            "nested": { "city": "Hue" },
            "by_day": { "7": true },
        }))
        .unwrap();
        assert_eq!(ask.city, "Hanoi");
        assert_eq!(ask.days, Some(3));
        let units = [
            Unit::Celsius,
            Unit::Within { degrees: 2.0 },
            Unit::Pair(1, 2),
        ];
        assert_eq!(ask.units, units);
        assert_eq!(ask.nested.unwrap().city, "Hue");
        assert!(ask.by_day[&7]);
    }

    #[test]
    fn what_is_wrong_and_where() {
        for (value, says) in [
            (json!({}), "`city` is missing"),
            (
                json!({ "city": "Hue", "nested": { "days": 1 } }),
                "`nested.city` is missing",
            ),
            (
                json!({ "city": "Hue", "dya": 2 }),
                "unknown argument `dya`: did you mean `days`?",
            ),
            (
                json!({ "city": "Hue", "nested": { "city": "Hue", "dys": 1 } }),
                "unknown argument `nested.dys`: did you mean `nested.days`?",
            ),
            (
                json!({ "city": "Hue", "town": "Hue" }),
                "`city` is given twice",
            ),
            (
                json!({ "city": "Hue", "days": "3" }),
                "`days`: invalid type: string \"3\", expected u8",
            ),
            (
                json!({ "city": "Hue", "days": 300 }),
                "`days`: invalid value: integer `300`, expected u8",
            ),
            (
                json!({ "city": "Hue", "units": ["celsius", "kelvin"] }),
                "`units[1]`: unknown variant `kelvin`, expected one of `celsius`, `within`, `pair`",
            ),
            (
                json!({ "city": "Hue", "units": [{ "within": { "degree": 1 } }] }),
                "unknown argument `units[0].within.degree`: did you mean `units[0].within.degrees`?",
            ),
            (json!([]), "invalid type: an array, expected an object"),
        ] {
            assert_eq!(wrong(value), says);
        }
        let far = wrong(json!({ "city": "Hue", "temperature": 1 }));
        assert!(
            far.starts_with("unknown argument `temperature`: there are `city`"),
            "{far}"
        );
    }

    #[test]
    fn a_map_takes_any_name() {
        let map: BTreeMap<String, u8> = from_value(&json!({ "a": 1, "b": 2 })).unwrap();
        assert_eq!(map.len(), 2);
        let wrong = from_value::<BTreeMap<u8, bool>>(&json!({ "a": true })).unwrap_err();
        assert!(wrong.to_string().contains("string \"a\""), "{wrong}");
    }

    #[test]
    fn a_number_past_an_f64_is_refused() {
        let value = giong_json::parse("1e999").unwrap();
        assert!(from_value::<f64>(&value).is_err());
    }
}
