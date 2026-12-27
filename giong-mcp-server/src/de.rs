//! Reads a [`Value`] into any `Deserialize` type and says what is wrong in
//! words an agent can act on: which argument is missing, unknown or of
//! another type, where it is, and which name was probably meant.

use std::fmt;

use giong_json::{Map, Value};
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

/// Reads a `T` whose fields all arrive as texts, by the same rules.
pub(crate) fn from_texts<'de, T: Deserialize<'de>>(values: &'de Value) -> Result<T, Error> {
    match values {
        Value::Object(values) => T::deserialize(Texts(values)),
        other => from_value(other),
    }
}

struct Texts<'de>(&'de Map);

impl<'de> Texts<'de> {
    fn read<V: Visitor<'de>>(
        self,
        fields: Option<&'static [&'static str]>,
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_map(Entries {
            left: self.0.iter(),
            value: None,
            fields,
            texts: true,
        })
    }
}

impl<'de> de::Deserializer<'de> for Texts<'de> {
    type Error = Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.read(None, visitor)
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        self.read(Some(fields), visitor)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_newtype_struct(self)
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf
        unit unit_struct seq tuple tuple_struct map identifier ignored_any option enum
    }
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
                texts: false,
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
                texts: false,
            }),
        }
    }

    fn deserialize_f32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.value {
            // serde would make it an infinity.
            Value::Number(n) if (n.as_f64() as f32).is_infinite() => {
                Err(de::Error::custom("the number is too large"))
            }
            _ => self.deserialize_any(visitor),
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
        ignore(self.field, visitor)
    }

    whole_numbers! {
        deserialize_i8 deserialize_i16 deserialize_i32 deserialize_i64 deserialize_i128
        deserialize_u8 deserialize_u16 deserialize_u32 deserialize_u64 deserialize_u128
    }

    serde::forward_to_deserialize_any! {
        bool f64 char str string bytes byte_buf
        unit unit_struct seq tuple tuple_struct map identifier
    }
}

/// What a value is read as to skip it, which is refused when it is there
/// because the struct has no such `field`.
fn ignore<'de, V: Visitor<'de>>(
    field: Option<(&str, &'static [&'static str])>,
    visitor: V,
) -> Result<V::Value, Error> {
    match field {
        // A field declared as `IgnoredAny` is in the list.
        Some((name, known)) if !known.contains(&name) => Err(Error::unknown("", known)),
        _ => visitor.visit_unit(),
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
    /// Texts stand for numbers and booleans too.
    texts: bool,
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
        seed.deserialize(Text::new(key)).map(Some)
    }

    fn next_value_seed<T: DeserializeSeed<'de>>(&mut self, seed: T) -> Result<T::Value, Error> {
        let (key, value) = self.value.take().expect("serde asks for a key first");
        let field = self.fields.map(|fields| (key, fields));
        match value {
            Value::String(text) if self.texts => seed.deserialize(Text { text, field }),
            _ => seed.deserialize(De { value, field }),
        }
        .map_err(|e| match e.what {
            // From `deserialize_ignored_any`, about this very key.
            What::Unknown { name, known } if name.is_empty() => Error::unknown(key, known),
            _ => e.under(key),
        })
    }
}

/// A text where the type may want a number or a boolean: an object's key,
/// since JSON has only text there, an argument somebody typed, or a part of
/// a URI.
pub(crate) struct Text<'de> {
    text: &'de str,
    /// As in [`De`].
    field: Option<(&'de str, &'static [&'static str])>,
}

impl<'de> Text<'de> {
    pub(crate) fn new(text: &'de str) -> Self {
        Self { text, field: None }
    }
}

macro_rules! parsed_keys {
    ($($method:ident $visit:ident $ty:ty;)*) => {$(
        fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
            match self.text.parse::<$ty>() {
                Ok(v) => visitor.$visit(v),
                Err(_) => visitor.visit_borrowed_str(self.text),
            }
        }
    )*};
}

impl<'de> de::Deserializer<'de> for Text<'de> {
    type Error = Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        visitor.visit_borrowed_str(self.text)
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        ignore(self.field, visitor)
    }

    fn deserialize_f64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.text.parse::<f64>() {
            // JSON has no `nan` or `inf`, so no handler expects one.
            Ok(v) if v.is_finite() => visitor.visit_f64(v),
            _ => visitor.visit_borrowed_str(self.text),
        }
    }

    fn deserialize_f32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.text.parse::<f32>() {
            Ok(v) if v.is_finite() => visitor.visit_f32(v),
            _ => visitor.visit_borrowed_str(self.text),
        }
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
        deserialize_i128 visit_i128 i128;
        deserialize_u128 visit_u128 u128;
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
        visitor.visit_enum(self.text.into_deserializer())
    }

    serde::forward_to_deserialize_any! {
        char str string bytes byte_buf unit unit_struct seq tuple tuple_struct map struct
        identifier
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

    use super::{from_texts, from_value, Value};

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
    fn texts_become_what_the_fields_want() {
        #[derive(Debug, Deserialize, PartialEq)]
        struct Id(u64);
        #[derive(Debug, Deserialize, PartialEq)]
        struct Typed {
            id: Id,
            text: String,
            ratio: Option<f32>,
            #[serde(default)]
            yes: bool,
            unit: Option<Unit>,
        }
        let read = |value: Value| from_texts::<Typed>(&value).map_err(|e| e.to_string());
        let all = json!({ "id": "7", "text": "12", "ratio": "0.5", "yes": "true",
                          "unit": "celsius" });
        let expected = Typed {
            id: Id(7),
            text: "12".into(),
            ratio: Some(0.5),
            yes: true,
            unit: Some(Unit::Celsius),
        };
        assert_eq!(read(all.clone()), Ok(expected));
        #[derive(Deserialize)]
        struct Wrapped(Typed);
        let wrapped: Wrapped = from_texts(&all).unwrap();
        assert_eq!(wrapped.0.id, Id(7));
        for (value, says) in [
            (json!({ "id": "7" }), "`text` is missing"),
            (
                json!({ "id": "-7", "text": "" }),
                "`id`: invalid type: string \"-7\", expected u64",
            ),
            (
                json!({ "id": "7", "text": "", "ratio": "nan" }),
                "`ratio`: invalid type: string \"nan\", expected f32",
            ),
            (
                json!({ "id": "7", "text": "", "ratio": "1e39" }),
                "`ratio`: invalid type: string \"1e39\", expected f32",
            ),
            (
                json!({ "id": "7", "text": "", "unit": "kelvin" }),
                "`unit`: unknown variant `kelvin`, expected one of `celsius`, `within`, `pair`",
            ),
            (
                json!({ "id": "7", "test": "" }),
                "unknown argument `test`: did you mean `text`?",
            ),
        ] {
            assert_eq!(read(value).unwrap_err(), says);
        }
        // An f64 has no text for these either.
        #[derive(Debug, Deserialize)]
        struct Wide {
            #[serde(rename = "at")]
            _at: f64,
        }
        assert!(from_texts::<Wide>(&json!({ "at": "1e39" })).is_ok());
        for text in ["nan", "inf", "-inf", "1e999"] {
            let wrong = from_texts::<Wide>(&json!({ "at": text })).unwrap_err();
            let says = format!("`at`: invalid type: string \"{text}\", expected f64");
            assert_eq!(wrong.to_string(), says);
        }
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
        // Nor does one past an f32 become an infinity.
        let value = json!(-1e39);
        assert!(from_value::<f32>(&value).is_err());
        assert_eq!(from_value::<f64>(&value), Ok(-1e39));
    }
}
