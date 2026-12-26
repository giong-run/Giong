//! The JSON Schema of a type, asked of its own `Deserialize`.
//!
//! What `#[derive(Deserialize)]` writes tells its deserializer the names of
//! a struct's fields and what each field wants to read. So a deserializer
//! that only listens learns the type: [`run`] walks it one path at a time,
//! notes what is wanted at the end of the path, and stops there with an
//! error, so that no value has to be made on the way and a field that checks
//! what it reads hides nothing beside it.
//!
//! Which fields must be there, and which names are aliases, is asked with
//! values: a struct read from too little says what is missing, and one that
//! is given a field twice says what the field is called.
//!
//! This runs once for each tool while the server is built, never for a call.

use giong_json::{json, Map, Value};
use serde::de::value::BorrowedStrDeserializer;
use serde::de::{self, DeserializeOwned, DeserializeSeed, IntoDeserializer, Visitor};
use std::cell::RefCell;

use crate::de::{De, Error, What};

/// Which way values of the type travel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Direction {
    /// From the model: names the type does not have are refused, and an
    /// `Option` is an argument that may be left out.
    Input,
    /// To the client: an `Option` that is `None` is written as `null`.
    Output,
}

/// The schema of `T`. A part of the type serde says nothing about (an enum
/// with a tag inside, a flattened struct) is `{}`, which allows anything.
pub(crate) fn of<T: DeserializeOwned>(direction: Direction) -> Value {
    let mut walk = Walk {
        direction,
        open: Vec::new(),
        defs: Vec::new(),
        left: MAX_NODES,
    };
    let mut schema = walk.at::<T>(&mut Vec::new()).schema;
    if !walk.defs.is_empty() {
        let mut defs = Map::new();
        for def in walk.defs {
            defs.insert(def.key, def.schema);
        }
        schema["$defs"] = Value::Object(defs);
    }
    schema
}

/// Parts of a type described at most, and how deep: a type may hold itself
/// through tuples and newtypes, whose names serde does not tell.
const MAX_NODES: u32 = 4096;
const MAX_DEPTH: usize = 64;

/// One step into a type.
#[derive(Clone, Debug)]
enum Step {
    Field(&'static str),
    /// An element of a list.
    Item,
    /// The element of a tuple that follows these.
    After(Vec<Value>),
    /// A value of a map.
    MapValue,
    Variant(&'static str),
}

/// What a type wants to read.
#[derive(Clone, Copy, Debug)]
enum Wants {
    Anything,
    Bool,
    Integer { min: Option<i64>, max: Option<u32> },
    Number,
    Char,
    Text,
    Nothing,
    List,
    Tuple(usize),
    Map,
    Struct(&'static str, &'static [&'static str]),
    Enum(&'static str, &'static [&'static str]),
}

/// What to do at the end of the path.
#[derive(Clone, Copy)]
enum Ask<'a> {
    /// Note what is wanted.
    Wants,
    /// Read this there.
    Read(&'a Value),
    /// Read a struct there that has this field twice.
    Twice(&'static str, &'a Value),
}

#[derive(Default)]
struct Found {
    wants: Option<Wants>,
    /// It is an `Option`.
    optional: bool,
    /// How reading went.
    read: Option<Result<(), Error>>,
}

/// Runs `T::deserialize` along `path` and asks at its end.
fn run<T: DeserializeOwned>(path: &[Step], ask: Ask<'_>) -> Found {
    let found = RefCell::new(Found::default());
    // Always an error: `Listener` never gives a value.
    let _ = T::deserialize(Listener {
        path,
        ask,
        found: &found,
    });
    found.into_inner()
}

/// The deserializer that listens.
#[derive(Clone, Copy)]
struct Listener<'a> {
    path: &'a [Step],
    ask: Ask<'a>,
    found: &'a RefCell<Found>,
}

fn stop() -> Error {
    de::Error::custom("the end of the path")
}

impl<'a> Listener<'a> {
    fn end<V: Visitor<'a>>(
        self,
        wants: Wants,
        visitor: V,
        read: impl FnOnce(De<'a>, V) -> Result<V::Value, Error>,
    ) -> Result<V::Value, Error> {
        self.found.borrow_mut().wants = Some(wants);
        let result = match self.ask {
            Ask::Wants => return Err(stop()),
            Ask::Read(value) => read(De::new(value), visitor),
            Ask::Twice(name, value) => visitor.visit_map(Twice {
                name,
                value,
                left: 2,
            }),
        };
        self.found.borrow_mut().read = Some(result.map(drop));
        Err(stop())
    }

    fn deeper(self) -> Option<(&'a Step, Self)> {
        let (step, path) = self.path.split_first()?;
        Some((step, Self { path, ..self }))
    }
}

macro_rules! wants {
    ($($method:ident $wants:expr;)*) => {$(
        fn $method<V: Visitor<'a>>(self, visitor: V) -> Result<V::Value, Error> {
            self.end($wants, visitor, |de, v| de::Deserializer::$method(de, v))
        }
    )*};
}

fn integer(min: Option<i64>, max: Option<u32>) -> Wants {
    Wants::Integer { min, max }
}

impl<'a> de::Deserializer<'a> for Listener<'a> {
    type Error = Error;

    wants! {
        deserialize_any Wants::Anything;
        deserialize_ignored_any Wants::Anything;
        deserialize_bytes Wants::Anything;
        deserialize_byte_buf Wants::Anything;
        deserialize_bool Wants::Bool;
        deserialize_i8 integer(Some(i8::MIN.into()), Some(i8::MAX as u32));
        deserialize_i16 integer(Some(i16::MIN.into()), Some(i16::MAX as u32));
        deserialize_i32 integer(Some(i32::MIN.into()), Some(i32::MAX as u32));
        deserialize_i64 integer(None, None);
        deserialize_i128 integer(None, None);
        deserialize_u8 integer(Some(0), Some(u8::MAX.into()));
        deserialize_u16 integer(Some(0), Some(u16::MAX.into()));
        deserialize_u32 integer(Some(0), Some(u32::MAX));
        deserialize_u64 integer(Some(0), None);
        deserialize_u128 integer(Some(0), None);
        deserialize_f32 Wants::Number;
        deserialize_f64 Wants::Number;
        deserialize_char Wants::Char;
        deserialize_str Wants::Text;
        deserialize_string Wants::Text;
        deserialize_identifier Wants::Text;
        deserialize_unit Wants::Nothing;
    }

    fn deserialize_option<V: Visitor<'a>>(self, visitor: V) -> Result<V::Value, Error> {
        if self.path.is_empty() {
            self.found.borrow_mut().optional = true;
            if let Ask::Read(Value::Null) = self.ask {
                let read = visitor.visit_none().map(drop);
                self.found.borrow_mut().read = Some(read);
                return Err(stop());
            }
        }
        visitor.visit_some(self)
    }

    fn deserialize_unit_struct<V: Visitor<'a>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        self.deserialize_unit(visitor)
    }

    fn deserialize_newtype_struct<V: Visitor<'a>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_seq<V: Visitor<'a>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.deeper() {
            None => self.end(Wants::List, visitor, |de, v| de.deserialize_seq(v)),
            Some((_, listener)) => visitor.visit_seq(OneItem::new(listener, &[])),
        }
    }

    fn deserialize_tuple<V: Visitor<'a>>(self, len: usize, visitor: V) -> Result<V::Value, Error> {
        match self.deeper() {
            Some((Step::After(before), listener)) => {
                visitor.visit_seq(OneItem::new(listener, before))
            }
            _ => self.end(Wants::Tuple(len), visitor, |de, v| {
                de.deserialize_tuple(len, v)
            }),
        }
    }

    fn deserialize_tuple_struct<V: Visitor<'a>>(
        self,
        _name: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Error> {
        self.deserialize_tuple(len, visitor)
    }

    fn deserialize_map<V: Visitor<'a>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.deeper() {
            None => self.end(Wants::Map, visitor, |de, v| de.deserialize_map(v)),
            // "0" is a key for maps by text and by number.
            Some((_, listener)) => visitor.visit_map(OneEntry::new("0", listener)),
        }
    }

    fn deserialize_struct<V: Visitor<'a>>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        match self.deeper() {
            Some((Step::Field(field), listener)) => {
                visitor.visit_map(OneEntry::new(field, listener))
            }
            _ => self.end(Wants::Struct(name, fields), visitor, |de, v| {
                de.deserialize_struct(name, fields, v)
            }),
        }
    }

    fn deserialize_enum<V: Visitor<'a>>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        match self.deeper() {
            Some((Step::Variant(variant), listener)) => {
                visitor.visit_enum(OneVariant { variant, listener })
            }
            _ => self.end(Wants::Enum(name, variants), visitor, |de, v| {
                de.deserialize_enum(name, variants, v)
            }),
        }
    }
}

/// A list of the values `before`, then what the path leads to.
struct OneItem<'a> {
    before: std::slice::Iter<'a, Value>,
    last: Option<Listener<'a>>,
}

impl<'a> OneItem<'a> {
    fn new(last: Listener<'a>, before: &'a [Value]) -> Self {
        Self {
            before: before.iter(),
            last: Some(last),
        }
    }
}

impl<'a> de::SeqAccess<'a> for OneItem<'a> {
    type Error = Error;

    fn next_element_seed<T: DeserializeSeed<'a>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Error> {
        if let Some(value) = self.before.next() {
            return seed.deserialize(De::new(value)).map(Some);
        }
        match self.last.take() {
            Some(listener) => seed.deserialize(listener).map(Some),
            None => Ok(None),
        }
    }
}

/// An object with the one entry the path leads to.
struct OneEntry<'a> {
    name: &'static str,
    listener: Listener<'a>,
    done: bool,
}

impl<'a> OneEntry<'a> {
    fn new(name: &'static str, listener: Listener<'a>) -> Self {
        Self {
            name,
            listener,
            done: false,
        }
    }
}

impl<'a> de::MapAccess<'a> for OneEntry<'a> {
    type Error = Error;

    fn next_key_seed<K: DeserializeSeed<'a>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Error> {
        if std::mem::replace(&mut self.done, true) {
            return Ok(None);
        }
        seed.deserialize(crate::de::Text::new(self.name)).map(Some)
    }

    fn next_value_seed<T: DeserializeSeed<'a>>(&mut self, seed: T) -> Result<T::Value, Error> {
        seed.deserialize(self.listener)
    }
}

/// An object with one entry twice.
struct Twice<'a> {
    name: &'static str,
    value: &'a Value,
    left: u8,
}

impl<'a> de::MapAccess<'a> for Twice<'a> {
    type Error = Error;

    fn next_key_seed<K: DeserializeSeed<'a>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Error> {
        if self.left == 0 {
            return Ok(None);
        }
        self.left -= 1;
        seed.deserialize(BorrowedStrDeserializer::new(self.name))
            .map(Some)
    }

    fn next_value_seed<T: DeserializeSeed<'a>>(&mut self, seed: T) -> Result<T::Value, Error> {
        // What is wrong with the value is not about the entry.
        seed.deserialize(De::new(self.value))
            .map_err(de::Error::custom)
    }
}

struct OneVariant<'a> {
    variant: &'static str,
    listener: Listener<'a>,
}

impl<'a> de::EnumAccess<'a> for OneVariant<'a> {
    type Error = Error;
    type Variant = Listener<'a>;

    fn variant_seed<T: DeserializeSeed<'a>>(
        self,
        seed: T,
    ) -> Result<(T::Value, Listener<'a>), Error> {
        let variant = seed.deserialize(self.variant.into_deserializer())?;
        Ok((variant, self.listener))
    }
}

impl<'a> de::VariantAccess<'a> for Listener<'a> {
    type Error = Error;

    fn unit_variant(self) -> Result<(), Error> {
        self.found.borrow_mut().wants = Some(Wants::Nothing);
        Err(stop())
    }

    fn newtype_variant_seed<T: DeserializeSeed<'a>>(self, seed: T) -> Result<T::Value, Error> {
        seed.deserialize(self)
    }

    fn tuple_variant<V: Visitor<'a>>(self, len: usize, visitor: V) -> Result<V::Value, Error> {
        de::Deserializer::deserialize_tuple(self, len, visitor)
    }

    fn struct_variant<V: Visitor<'a>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        // No name: the enum is what may hold itself.
        de::Deserializer::deserialize_struct(self, "", fields, visitor)
    }
}

/// Texts that a type which checks its text is likely to take.
const TEXTS: &[&str] = &[
    "",
    "a",
    "0",
    "127.0.0.1",
    "127.0.0.1:80",
    "2000-01-01",
    "00:00:00",
    "2000-01-01T00:00:00Z",
    "00000000-0000-0000-0000-000000000000",
    "http://a.example/",
    "a@a.example",
    "/",
];

/// One part of a type.
struct Node {
    schema: Value,
    /// Values its type is likely to read.
    samples: Vec<Value>,
    optional: bool,
}

/// A struct or enum with a name: its names' place in memory tells it from
/// another type of the same name.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Identity {
    name: &'static str,
    names: *const &'static str,
    len: usize,
}

struct Open {
    who: Identity,
    /// Its key in `$defs`, once something inside it refers to it.
    key: Option<String>,
}

struct Def {
    who: Identity,
    key: String,
    schema: Value,
}

struct Walk {
    direction: Direction,
    /// The structs and enums around the part being described.
    open: Vec<Open>,
    defs: Vec<Def>,
    left: u32,
}

impl Walk {
    fn at<T: DeserializeOwned>(&mut self, path: &mut Vec<Step>) -> Node {
        if self.left == 0 || path.len() >= MAX_DEPTH {
            return Node {
                schema: json!({}),
                samples: Vec::new(),
                optional: false,
            };
        }
        self.left -= 1;
        let found = run::<T>(path, Ask::Wants);
        // Nothing noted: the type's own code failed before it asked.
        let wants = found.wants.unwrap_or(Wants::Anything);
        let (mut schema, mut samples) = self.describe::<T>(wants, path);
        if found.optional {
            samples.push(Value::Null);
            if self.direction == Direction::Output && schema != json!({}) {
                schema = json!({ "anyOf": [schema, { "type": "null" }] });
            }
        }
        Node {
            schema,
            samples,
            optional: found.optional,
        }
    }

    fn inside<T: DeserializeOwned>(&mut self, path: &mut Vec<Step>, step: Step) -> Node {
        path.push(step);
        let node = self.at::<T>(path);
        path.pop();
        node
    }

    fn describe<T: DeserializeOwned>(
        &mut self,
        wants: Wants,
        path: &mut Vec<Step>,
    ) -> (Value, Vec<Value>) {
        match wants {
            Wants::Anything => {
                let samples = vec![Value::Null, json!({}), json!([]), json!(""), json!(0)];
                (json!({}), samples)
            }
            Wants::Bool => (
                json!({ "type": "boolean" }),
                vec![json!(false), json!(true)],
            ),
            Wants::Integer { min, max } => {
                let mut schema = json!({ "type": "integer" });
                if let Some(min) = min {
                    schema["minimum"] = min.into();
                }
                if let Some(max) = max {
                    schema["maximum"] = max.into();
                }
                (schema, vec![json!(0), json!(1)])
            }
            Wants::Number => (json!({ "type": "number" }), vec![json!(0), json!(1)]),
            Wants::Char => (
                json!({ "type": "string", "minLength": 1, "maxLength": 1 }),
                vec![json!("a")],
            ),
            Wants::Text => (
                json!({ "type": "string" }),
                TEXTS.iter().map(|&t| t.into()).collect(),
            ),
            Wants::Nothing => (json!({ "type": "null" }), vec![Value::Null]),
            Wants::List => {
                let item = self.inside::<T>(path, Step::Item);
                let samples = std::iter::once(json!([]))
                    .chain(item.samples.into_iter().map(|s| Value::Array(vec![s])))
                    .collect();
                (json!({ "type": "array", "items": item.schema }), samples)
            }
            Wants::Tuple(len) => {
                let mut items = Vec::new();
                // Values for the elements before this one; `None` past one
                // whose type took no sample.
                let mut reached = Some(Vec::new());
                let mut samples = vec![json!([])];
                for i in 0..len {
                    let Some(before) = reached.take() else {
                        items.push(json!({}));
                        continue;
                    };
                    let item = self.inside::<T>(path, Step::After(before.clone()));
                    items.push(item.schema);
                    samples.clear();
                    for sample in item.samples {
                        let mut to_here = before.clone();
                        to_here.push(sample);
                        if i + 1 == len {
                            samples.push(Value::Array(to_here));
                            continue;
                        }
                        path.push(Step::After(to_here.clone()));
                        let asked = run::<T>(path, Ask::Wants).wants.is_some();
                        path.pop();
                        if asked {
                            reached = Some(to_here);
                            break;
                        }
                    }
                }
                let schema = json!({
                    "type": "array",
                    "prefixItems": items,
                    "minItems": len,
                    "maxItems": len,
                });
                (schema, samples)
            }
            Wants::Map => {
                let value = self.inside::<T>(path, Step::MapValue);
                let schema = json!({ "type": "object", "additionalProperties": value.schema });
                (schema, vec![json!({})])
            }
            Wants::Struct(name, fields) => {
                self.named(name, fields, |walk| walk.fields::<T>(fields, path))
            }
            Wants::Enum(name, variants) => {
                self.named(name, variants, |walk| walk.variants::<T>(variants, path))
            }
        }
    }

    /// Describes a struct or an enum with `describe`, or refers to it when
    /// it is the one being described: a type may hold itself.
    fn named(
        &mut self,
        name: &'static str,
        names: &'static [&'static str],
        describe: impl FnOnce(&mut Self) -> (Value, Vec<Value>),
    ) -> (Value, Vec<Value>) {
        let who = Identity {
            name,
            names: names.as_ptr(),
            len: names.len(),
        };
        if !name.is_empty() {
            if let Some(at) = self.open.iter().position(|o| o.who == who) {
                if at == 0 {
                    return (json!({ "$ref": "#" }), Vec::new());
                }
                let key = match &self.open[at].key {
                    Some(key) => key.clone(),
                    None => self.key(who),
                };
                self.open[at].key = Some(key.clone());
                return (reference(&key), Vec::new());
            }
        }
        self.open.push(Open { who, key: None });
        let (schema, samples) = describe(self);
        let open = self.open.pop().expect("pushed above");
        let Some(key) = open.key else {
            return (schema, samples);
        };
        let schema_ref = reference(&key);
        if !self.defs.iter().any(|d| d.key == key) {
            self.defs.push(Def { who, key, schema });
        }
        (schema_ref, samples)
    }

    /// The key of `who` in `$defs`: its name, or its name and a number when
    /// another type has it.
    fn key(&self, who: Identity) -> String {
        if let Some(def) = self.defs.iter().find(|d| d.who == who) {
            return def.key.clone();
        }
        let taken = |key: &str| {
            self.defs.iter().any(|d| d.key == key)
                || self.open.iter().any(|o| o.key.as_deref() == Some(key))
        };
        let numbered = (2..).map(|n| format!("{}{n}", who.name));
        std::iter::once(who.name.to_owned())
            .chain(numbered)
            .find(|key| !taken(key))
            .expect("one of all numbers is free")
    }

    fn variants<T: DeserializeOwned>(
        &mut self,
        variants: &'static [&'static str],
        path: &mut Vec<Step>,
    ) -> (Value, Vec<Value>) {
        let (mut plain, mut others, mut samples) = (Vec::new(), Vec::new(), Vec::new());
        for &variant in variants {
            path.push(Step::Variant(variant));
            let holds = run::<T>(path, Ask::Wants).wants;
            path.pop();
            if let Some(Wants::Nothing) = holds {
                plain.push(Value::from(variant));
                samples.push(Value::from(variant));
                continue;
            }
            let inner = self.inside::<T>(path, Step::Variant(variant));
            let mut schema = json!({
                "type": "object",
                "properties": {},
                "required": [variant],
                "additionalProperties": false,
            });
            schema["properties"][variant] = inner.schema;
            others.push(schema);
            samples.extend(inner.samples.into_iter().map(|sample| {
                let mut object = Map::new();
                object.insert(variant, sample);
                Value::Object(object)
            }));
        }
        let plain = (!plain.is_empty()).then(|| json!({ "type": "string", "enum": plain }));
        let schema = match (plain, others.is_empty()) {
            (Some(plain), true) => plain,
            (plain, _) => {
                let any: Vec<Value> = plain.into_iter().chain(others).collect();
                json!({ "anyOf": any })
            }
        };
        (schema, samples)
    }

    fn fields<T: DeserializeOwned>(
        &mut self,
        fields: &'static [&'static str],
        path: &mut Vec<Step>,
    ) -> (Value, Vec<Value>) {
        struct Field {
            name: &'static str,
            schema: Value,
            optional: bool,
            /// A value its type takes, if one was found.
            good: Option<Value>,
        }
        let mut known: Vec<Field> = Vec::new();
        for &name in fields {
            let node = self.inside::<T>(path, Step::Field(name));
            // Given twice, it says what it is really called.
            let mut real = name;
            let good = node.samples.into_iter().find(|sample| {
                match run::<T>(path, Ask::Twice(name, sample)).read {
                    Some(Err(e)) => match e.what {
                        What::Duplicate(called) => {
                            real = called;
                            true
                        }
                        _ => false,
                    },
                    // A type with its own `Deserialize` may not mind.
                    Some(Ok(())) => true,
                    None => false,
                }
            });
            if real == name {
                known.push(Field {
                    name,
                    schema: node.schema,
                    optional: node.optional,
                    good,
                });
            }
        }

        // Read from nothing, a struct names the first field it misses: give
        // it that one, and ask again.
        let mut sample = Map::new();
        let mut required: Vec<&str> = Vec::new();
        let complete = loop {
            let so_far = Value::Object(sample.clone());
            match run::<T>(path, Ask::Read(&so_far)).read {
                Some(Ok(())) => break true,
                Some(Err(Error {
                    what: What::Missing(name),
                    path: at,
                })) if at.is_empty() && !required.contains(&name) => {
                    required.push(name);
                    let good = known
                        .iter()
                        .find(|f| f.name == name)
                        .and_then(|f| f.good.as_ref());
                    match good {
                        Some(value) => sample.insert(name, value.clone()),
                        None => break false,
                    };
                }
                _ => break false,
            }
        };
        let mut properties = Map::new();
        let mut listed = Vec::new();
        for field in known {
            // Past a type that took none of the samples nothing is known:
            // an argument too many does less harm than one that is missing.
            let unknown = !complete && !field.optional;
            if unknown || required.contains(&field.name) {
                listed.push(field.name);
            }
            properties.insert(field.name, field.schema);
        }
        let mut schema = json!({ "type": "object", "properties": properties });
        if !listed.is_empty() {
            schema["required"] = json!(listed);
        }
        if self.direction == Direction::Input {
            schema["additionalProperties"] = false.into();
        }
        (schema, vec![Value::Object(sample)])
    }
}

fn reference(key: &str) -> Value {
    json!({ "$ref": format!("#/$defs/{key}") })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::IpAddr;
    use std::num::NonZeroU32;

    use serde::Deserialize;

    use super::*;

    fn input<T: DeserializeOwned>() -> Value {
        of::<T>(Direction::Input)
    }

    fn same(schema: Value, text: &str) {
        let expected = giong_json::parse(text).unwrap();
        assert_eq!(
            schema,
            expected,
            "{}",
            giong_json::to_string_pretty(&schema)
        );
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "lowercase")]
    #[allow(dead_code)]
    enum Unit {
        Celsius,
        Fahrenheit,
    }

    #[test]
    fn fields_types_and_which_are_needed() {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        #[allow(dead_code)]
        struct Ask {
            city: String,
            #[serde(alias = "for", alias = "span")]
            how_long: u8,
            unit: Option<Unit>,
            #[serde(default)]
            exact: bool,
            tags: Vec<String>,
            #[serde(skip)]
            cached: Option<String>,
            depth: f32,
            limits: HashMap<String, i32>,
        }
        same(
            input::<Ask>(),
            r#"{
                "type": "object",
                "properties": {
                    "city": { "type": "string" },
                    "howLong": { "type": "integer", "minimum": 0, "maximum": 255 },
                    "unit": { "type": "string", "enum": ["celsius", "fahrenheit"] },
                    "exact": { "type": "boolean" },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "depth": { "type": "number" },
                    "limits": {
                        "type": "object",
                        "additionalProperties": {
                            "type": "integer", "minimum": -2147483648, "maximum": 2147483647
                        }
                    }
                },
                "required": ["city", "howLong", "tags", "depth", "limits"],
                "additionalProperties": false
            }"#,
        );
    }

    #[test]
    fn variants_that_hold_something() {
        #[derive(Deserialize)]
        #[allow(dead_code)]
        enum Shape {
            Empty,
            Circle(f64),
            Line(u8, char),
            Box { width: u64, height: Option<u64> },
        }
        same(
            input::<Shape>(),
            r#"{ "anyOf": [
                { "type": "string", "enum": ["Empty"] },
                { "type": "object", "properties": { "Circle": { "type": "number" } },
                  "required": ["Circle"], "additionalProperties": false },
                { "type": "object", "properties": { "Line": {
                    "type": "array",
                    "prefixItems": [
                        { "type": "integer", "minimum": 0, "maximum": 255 },
                        { "type": "string", "minLength": 1, "maxLength": 1 }
                    ],
                    "minItems": 2, "maxItems": 2 } },
                  "required": ["Line"], "additionalProperties": false },
                { "type": "object", "properties": { "Box": {
                    "type": "object",
                    "properties": {
                        "width": { "type": "integer", "minimum": 0 },
                        "height": { "type": "integer", "minimum": 0 }
                    },
                    "required": ["width"], "additionalProperties": false } },
                  "required": ["Box"], "additionalProperties": false }
            ] }"#,
        );
    }

    /// Types that check what they read are described all the same, and so is
    /// what stands after them.
    #[test]
    fn types_that_check_what_they_read() {
        #[derive(Deserialize)]
        #[serde(try_from = "String")]
        struct Email;
        impl TryFrom<String> for Email {
            type Error = String;
            fn try_from(s: String) -> Result<Self, String> {
                s.contains('@').then_some(Email).ok_or("no @".into())
            }
        }
        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct Checked {
            address: IpAddr,
            email: Email,
            count: NonZeroU32,
            pair: (NonZeroU32, Email, bool),
            #[serde(default)]
            note: String,
        }
        let schema = input::<Checked>();
        assert_eq!(
            schema["required"],
            json!(["address", "email", "count", "pair"])
        );
        assert_eq!(schema["properties"]["email"], json!({ "type": "string" }));
        assert_eq!(
            schema["properties"]["pair"]["prefixItems"][2],
            json!({ "type": "boolean" })
        );
    }

    /// When no sample is taken, what cannot be found out is asked for.
    #[test]
    fn a_type_that_takes_no_sample() {
        #[derive(Deserialize)]
        #[serde(try_from = "String")]
        struct Never;
        impl TryFrom<String> for Never {
            type Error = String;
            fn try_from(_: String) -> Result<Self, String> {
                Err("no".into())
            }
        }
        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct Holder {
            first: String,
            never: Never,
            #[serde(default)]
            unsure: u8,
            may: Option<u8>,
            #[serde(default)]
            pair: Option<(Never, u8)>,
        }
        let schema = input::<Holder>();
        assert_eq!(
            schema["properties"]["pair"]["prefixItems"],
            json!([{ "type": "string" }, {}])
        );
        assert_eq!(schema["required"], json!(["first", "never", "unsure"]));
    }

    #[test]
    fn a_type_that_holds_itself() {
        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct Tree {
            name: String,
            children: Vec<Tree>,
            parent: Option<Box<Tree>>,
        }
        same(
            input::<Tree>(),
            r##"{
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "children": { "type": "array", "items": { "$ref": "#" } },
                    "parent": { "$ref": "#" }
                },
                "required": ["name", "children"],
                "additionalProperties": false
            }"##,
        );

        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct Forest {
            oak: Tree,
            pine: Tree,
            other: other::Tree,
        }
        mod other {
            #[derive(serde::Deserialize)]
            #[allow(dead_code)]
            pub(super) struct Tree {
                next: Option<Box<Tree>>,
            }
        }
        let schema = input::<Forest>();
        let fields = &schema["properties"];
        assert_eq!(fields["oak"], json!({ "$ref": "#/$defs/Tree" }));
        assert_eq!(fields["pine"], fields["oak"]);
        assert_eq!(fields["other"], json!({ "$ref": "#/$defs/Tree2" }));
        let defs = schema["$defs"].as_object().unwrap();
        assert_eq!(defs.len(), 2);
        assert_eq!(
            defs["Tree"]["properties"]["children"]["items"],
            json!({ "$ref": "#/$defs/Tree" })
        );
        assert_eq!(
            defs["Tree2"]["properties"]["next"],
            json!({ "$ref": "#/$defs/Tree2" })
        );
        assert_eq!(schema["required"], json!(["oak", "pine", "other"]));
    }

    /// Newtypes and tuples have no name to tell that a type holds itself.
    #[test]
    fn a_nameless_type_that_holds_itself_ends() {
        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct Lists(Vec<Lists>);
        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct Pairs(Vec<Pairs>, Vec<Pairs>);
        assert_eq!(input::<Lists>()["type"], "array");
        assert_eq!(input::<Pairs>()["type"], "array");
    }

    #[test]
    fn what_serde_does_not_tell_allows_anything() {
        #[derive(Deserialize)]
        #[serde(tag = "kind")]
        #[allow(dead_code)]
        enum Tagged {
            A { a: u8 },
            B,
        }
        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct Holder {
            tagged: Tagged,
            any: Value,
        }
        let schema = input::<Holder>();
        assert_eq!(schema["properties"]["tagged"], json!({}));
        assert_eq!(schema["properties"]["any"], json!({}));
        assert_eq!(input::<Tagged>(), json!({}));
        assert_eq!(input::<()>(), json!({ "type": "null" }));
    }

    /// `None` is written as `null`, so a client that checks an answer has to
    /// allow it.
    #[test]
    fn an_answer_may_hold_null() {
        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct Answer {
            wind: Option<f64>,
            city: String,
        }
        same(
            of::<Answer>(Direction::Output),
            r#"{
                "type": "object",
                "properties": {
                    "wind": { "anyOf": [{ "type": "number" }, { "type": "null" }] },
                    "city": { "type": "string" }
                },
                "required": ["city"]
            }"#,
        );
    }
}
