//! With the `serde` feature: request bodies as JSON or as an HTML form, and
//! query strings, as structs.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;

use giong::error::Code;
use serde::de::value::{CowStrDeserializer, SeqDeserializer};
use serde::de::{self, DeserializeSeed, IntoDeserializer, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;

use crate::percent;
use crate::{Error, Req};

impl<S> Req<S> {
    /// The body, parsed as JSON into `T`.
    ///
    /// ```
    /// use std::borrow::Cow;
    /// use giong_web::{json, Error, Req, Response};
    ///
    /// #[derive(serde::Deserialize)]
    /// struct NewUser<'a> {
    ///     #[serde(borrow)]
    ///     name: Cow<'a, str>,
    ///     email: String,
    /// }
    ///
    /// async fn create(req: Req) -> Result<Response, Error> {
    ///     let user: NewUser = req.json()?;
    ///     json(201, &giong_json::json!({ "name": (user.name), "email": (user.email) }))
    /// }
    /// ```
    ///
    /// # Strings: `String` or `Cow<str>`, not `&str`
    ///
    /// A field that is a `String` owns its text. A `Cow<'a, str>` field
    /// marked `#[serde(borrow)]` borrows it from the body when the JSON
    /// string has no escape and owns it when it has one (`\"`, `\n`,
    /// `\u00e9`), which saves a copy for most strings. A `&str` field can
    /// only borrow, so it fails on any escaped string: that is the
    /// program's mistake, not the client's, and is answered `500` with a
    /// logged cause that says to use one of the two, never a `4xx` that
    /// would blame valid JSON.
    ///
    /// The body is read by giong-json, strictly:
    ///
    /// * An object that repeats a key is refused, so that two programs
    ///   that read the same body cannot see different values (one taking
    ///   the first copy, the other the last).
    /// * Arrays and objects may nest 128 deep, no more.
    /// * A struct is read from an object only, not from an array of its
    ///   fields in order.
    /// * Floats are read correctly rounded, and a number too large for an
    ///   `f64` is refused rather than read as infinity.
    ///
    /// # Errors
    ///
    /// * `415` (`GIONG-E1208`) unless the `Content-Type` is
    ///   `application/json` or another JSON type (`application/*+json`).
    /// * `400` (`GIONG-E1207`) when the body is not valid JSON, repeats a
    ///   key or nests too deep, and `422` (`GIONG-E1207`) when it is JSON
    ///   of the wrong shape: a missing field, a string where a number
    ///   belongs. The detail quotes giong-json's error, with its own code
    ///   (`GIONG-E4301` to `GIONG-E4309`) and the line and column.
    /// * `500` (`GIONG-E1210`) when `T` has a `&str` field and the string
    ///   has an escape (see above), or the route reads its body as a
    ///   stream; the logged cause says what to change.
    pub fn json<'a, T: Deserialize<'a>>(&'a self) -> Result<T, Error> {
        self.expect_type(is_json, "a JSON body with Content-Type: application/json")?;
        if self.body_stream().is_some() {
            return Err(not_received(
                "Req::json",
                "read the body with Req::body_stream (BodyStream::read_to_end, then \
                 giong_json::serde::from_slice), or move the route out of the streaming router.",
            ));
        }
        giong_json::serde::from_slice(self.body()).map_err(|e| {
            let shown = e.to_string();
            if cannot_borrow(&shown) {
                return borrow_bug("Req::json", "a JSON string with an escape", &shown);
            }
            let status = match e.kind() {
                giong_json::ErrorKind::Mismatch => 422,
                _ => 400,
            };
            Error::coded(status, Code::WebBadBody, format!("request body: {shown}"))
        })
    }

    /// The body of an HTML form, parsed into `T`: a struct whose fields are
    /// the form's.
    ///
    /// ```
    /// use giong_web::{Error, Req, Response};
    ///
    /// #[derive(serde::Deserialize)]
    /// struct SignUp {
    ///     email: String,
    ///     age: Option<u8>,
    ///     #[serde(default)]
    ///     newsletter: bool, // a checkbox
    /// }
    ///
    /// // <form method="post" action="/sign-up">
    /// async fn sign_up(req: Req) -> Result<Response, Error> {
    ///     let form: SignUp = req.form()?;
    ///     # let _ = (form.email, form.age, form.newsletter);
    ///     Ok(Response::redirect(303, "/welcome"))
    /// }
    /// ```
    ///
    /// This is what a `<form method="post">` sends, and `curl -d`:
    /// `application/x-www-form-urlencoded`. A form with files is sent as
    /// `multipart/form-data`: see [`multipart`](Self::multipart).
    ///
    /// The fields are read as those of [`query`](Self::query), by the same
    /// strict rule (a field that is read appears once), and:
    ///
    /// * a `bool` is also `true` for `on`, what a checkbox sends when it is
    ///   checked. An unchecked one sends nothing, hence `#[serde(default)]`;
    /// * for a field that may repeat (checkboxes that share a name, a
    ///   `<select multiple>`), read the form as `Vec<(String, String)>`:
    ///   every field with its value, in order.
    ///
    /// The form can come from a page of another site, sent by the user's
    /// browser along with the user's cookies, unless these are
    /// `SameSite=Lax` or `Strict`, as those of
    /// [`SetCookie`](crate::SetCookie) are.
    ///
    /// # Errors
    ///
    /// * `415` (`GIONG-E1208`) unless the `Content-Type` is
    ///   `application/x-www-form-urlencoded`.
    /// * `400` (`GIONG-E1207`) when the body is not valid percent-encoded
    ///   UTF-8, and `422` (`GIONG-E1207`) when it does not fit `T`: a
    ///   missing field, one that appears twice, a word where a number
    ///   belongs. The detail names the field.
    /// * `500` (`GIONG-E1210`) when `T` has a `&str` field and the value was
    ///   encoded, or the route reads its body as a stream; the logged cause
    ///   says what to change.
    pub fn form<'a, T: Deserialize<'a>>(&'a self) -> Result<T, Error> {
        self.expect_type(
            is_form,
            "a form with Content-Type: application/x-www-form-urlencoded",
        )?;
        if self.body_stream().is_some() {
            return Err(not_received(
                "Req::form",
                "move the route out of the streaming router.",
            ));
        }
        let bad =
            |status, why: &str| Error::coded(status, Code::WebBadBody, format!("form: {why}"));
        let body = std::str::from_utf8(self.body()).map_err(|_| bad(400, "it is not UTF-8"))?;
        from_pairs(body, Kind::Form).map_err(|e| {
            if cannot_borrow(&e.message) {
                return borrow_bug("Req::form", "a value with `+` or `%XX`", &e.message);
            }
            bad(if e.encoding { 400 } else { 422 }, &e.message)
        })
    }

    /// `415` unless the request's `Content-Type` `is` the one `expected`.
    fn expect_type(&self, is: fn(&str) -> bool, expected: &str) -> Result<(), Error> {
        let got = match self.header_str("content-type") {
            Some(t) if is(t) => return Ok(()),
            Some(t) => format!("got `{}`", cut(t)),
            None => "the request has no Content-Type".into(),
        };
        Err(Error::coded(
            415,
            Code::WebUnsupportedMediaType,
            format!("expected {expected}; {got}"),
        ))
    }

    /// The query string, parsed into `T`: a struct whose fields are the
    /// parameters.
    ///
    /// ```
    /// use giong_web::{Error, Req, Response};
    ///
    /// #[derive(serde::Deserialize)]
    /// struct Page {
    ///     page: Option<u32>,
    ///     per_page: Option<u32>,
    ///     sort: Option<String>,
    /// }
    ///
    /// // GET /users?page=2&sort=name
    /// async fn list(req: Req) -> Result<Response, Error> {
    ///     let p: Page = req.query()?;
    ///     let page = p.page.unwrap_or(1);
    ///     # let _ = (page, p.per_page, p.sort);
    ///     # Ok(Response::new(204))
    /// }
    /// ```
    ///
    /// Values are percent-decoded (`+` is a space) and read with the
    /// field's type: numbers, `bool` (`true`/`false`), `char`, strings,
    /// enums of unit variants. An `Option` field is `None` when the key is
    /// absent or its value empty. Unknown keys are ignored unless `T` says
    /// `#[serde(deny_unknown_fields)]`. String fields are `String`, or
    /// `Cow<'a, str>` with `#[serde(borrow)]`, as for [`json`](Self::json):
    /// a `&str` field cannot hold a value with `+` or `%XX`, and fails with
    /// a `500` whose logged cause says so.
    ///
    /// This and [`query_param`](Self::query_param) follow one strict rule:
    /// the whole query string must be valid percent-encoded UTF-8, and a
    /// key that is read (a field of `T`, every key of a map) must appear
    /// once. A field that is a sequence is refused too: one value per key. For
    /// keys that repeat on purpose, read the query string as
    /// `Vec<(String, String)>`: every key with its value, in order.
    ///
    /// # Errors
    ///
    /// `400` (`GIONG-E1205`) when a value does not parse, a required field
    /// is missing, a key appears twice, or the query string is not valid
    /// percent-encoding. The detail names the parameter.
    pub fn query<'a, T: Deserialize<'a>>(&'a self) -> Result<T, Error> {
        from_query(self.query_string().unwrap_or("")).map_err(|e| {
            if cannot_borrow(&e.message) {
                return borrow_bug("Req::query", "a value with `+` or `%XX`", &e.message);
            }
            Error::coded(
                400,
                Code::WebBadParameter,
                format!("query string: {}", e.message),
            )
        })
    }
}

/// serde's words when a `&str` (or `&[u8]`) field is given a string it
/// cannot lend, because it had to be unescaped.
fn cannot_borrow(message: &str) -> bool {
    message.contains("expected a borrowed string") || message.contains("expected a borrowed byte")
}

/// The `500` for a `&str` field given a value it cannot borrow: a mistake
/// in the program, which valid input from the client brings out.
fn borrow_bug(what: &str, value: &str, serde_says: &str) -> Error {
    Error::internal(giong::error::Error::new(
        Code::WebConfig,
        format!(
            "{what}: a `&str` field cannot hold {value}, which has to be decoded into a new \
             string ({serde_says})"
        ),
        "make the field a String, or a Cow<'a, str> marked #[serde(borrow)], which borrows \
         when it can and owns the string otherwise.",
    ))
}

/// The `500` for a body asked for on a route that streams it.
fn not_received(what: &str, fix: &'static str) -> Error {
    Error::internal(giong::error::Error::new(
        Code::WebConfig,
        format!(
            "{what} on a route that reads its body as a stream (Router::stream_bodies): the \
             body has not been received"
        ),
        fix,
    ))
}

/// The type of a `Content-Type`, without its parameters.
fn mime(content_type: &str) -> &str {
    content_type.split(';').next().unwrap_or("").trim()
}

fn is_form(content_type: &str) -> bool {
    mime(content_type).eq_ignore_ascii_case("application/x-www-form-urlencoded")
}

fn is_json(content_type: &str) -> bool {
    let mime = mime(content_type);
    let Some((kind, sub)) = mime.split_once('/') else {
        return false;
    };
    kind.eq_ignore_ascii_case("application")
        && (sub.eq_ignore_ascii_case("json") || sub.to_ascii_lowercase().ends_with("+json"))
}

fn cut(s: &str) -> &str {
    let mut end = s.len().min(100);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Why a query string or a form does not fit the type.
#[derive(Debug)]
pub(crate) struct DeError {
    message: String,
    /// Its percent-encoding is broken, whatever the type.
    encoding: bool,
}

impl fmt::Display for DeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for DeError {}

impl de::Error for DeError {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        DeError {
            message: msg.to_string(),
            encoding: false,
        }
    }
}

/// Where the pairs come from.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Query,
    /// Here `on` is `true`: a checkbox.
    Form,
}

impl Kind {
    /// What a key is called.
    fn key(self) -> &'static str {
        match self {
            Kind::Query => "parameter",
            Kind::Form => "field",
        }
    }
}

pub(crate) fn from_query<'de, T: Deserialize<'de>>(query: &'de str) -> Result<T, DeError> {
    from_pairs(query, Kind::Query)
}

fn from_pairs<'de, T: Deserialize<'de>>(pairs: &'de str, kind: Kind) -> Result<T, DeError> {
    T::deserialize(Query {
        pairs: Box::new(percent::query_pairs(pairs)),
        kind,
        key: Cow::Borrowed(""),
        value: None,
        seen: None,
    })
}

/// The whole query string, or form: a map from keys to values, or a sequence
/// of pairs.
struct Query<'de> {
    pairs: Box<dyn Iterator<Item = (&'de str, &'de str)> + 'de>,
    kind: Kind,
    key: Cow<'de, str>,
    value: Option<Cow<'de, str>>,
    /// The keys so far, when every key is read (a map): a key given twice
    /// is refused, as serde refuses a struct's field given twice. A struct
    /// ignores the keys it does not know, repeated or not.
    seen: Option<HashSet<Cow<'de, str>>>,
}

fn decoded(s: &str) -> Result<Cow<'_, str>, DeError> {
    percent::decode_query(s).map_err(|e| DeError {
        message: format!("{:?}: {}", cut(s), e.describe()),
        encoding: true,
    })
}

impl<'de> de::Deserializer<'de> for Query<'de> {
    type Error = DeError;

    /// A map, `giong_json::Value` and the like: every key is read.
    fn deserialize_any<V: Visitor<'de>>(mut self, visitor: V) -> Result<V::Value, DeError> {
        self.seen = Some(HashSet::new());
        visitor.visit_map(self)
    }

    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        self.deserialize_any(visitor)
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, DeError> {
        visitor.visit_map(self)
    }

    /// Every pair in order, keys that repeat included.
    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        visitor.visit_seq(self)
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct tuple
        tuple_struct enum identifier ignored_any
    }
}

impl<'de> SeqAccess<'de> for Query<'de> {
    type Error = DeError;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, DeError> {
        let Some((key, value)) = self.pairs.next() else {
            return Ok(None);
        };
        let pair = [decoded(key)?, decoded(value)?].map(|text| Part {
            text,
            kind: self.kind,
        });
        seed.deserialize(Pair(pair)).map(Some)
    }
}

/// A key and its value, as a tuple.
struct Pair<'de>([Part<'de>; 2]);

impl<'de> de::Deserializer<'de> for Pair<'de> {
    type Error = DeError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        let mut pair = SeqDeserializer::new(self.0.into_iter());
        let both = visitor.visit_seq(&mut pair)?;
        pair.end()?;
        Ok(both)
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map struct enum identifier ignored_any
    }
}

impl<'de> MapAccess<'de> for Query<'de> {
    type Error = DeError;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, DeError> {
        let Some((key, value)) = self.pairs.next() else {
            return Ok(None);
        };
        self.key = decoded(key)?;
        self.value = Some(decoded(value)?);
        if let Some(seen) = &mut self.seen {
            if !seen.insert(self.key.clone()) {
                return Err(de::Error::custom(format!(
                    "{} `{}` appears more than once; send one value per key",
                    self.kind.key(),
                    cut(&self.key)
                )));
            }
        }
        let key = Part {
            text: self.key.clone(),
            kind: self.kind,
        };
        seed.deserialize(key).map(Some)
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, DeError> {
        let value = Part {
            text: self.value.take().unwrap_or(Cow::Borrowed("")),
            kind: self.kind,
        };
        seed.deserialize(value).map_err(|e| {
            de::Error::custom(format!(
                "{} `{}`: {}",
                self.kind.key(),
                cut(&self.key),
                e.message
            ))
        })
    }
}

/// One key or value.
struct Part<'de> {
    text: Cow<'de, str>,
    kind: Kind,
}

impl Part<'_> {
    fn parse<T>(&self, expected: &str) -> Result<T, DeError>
    where
        T: std::str::FromStr,
        T::Err: fmt::Display,
    {
        self.text.parse().map_err(|e| {
            de::Error::custom(format!(
                "cannot read {:?} as {expected} ({e})",
                cut(&self.text)
            ))
        })
    }
}

macro_rules! parse_as {
    ($($method:ident => $visit:ident, $ty:ty, $expected:literal;)*) => {
        $(
            fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
                visitor.$visit(self.parse::<$ty>($expected)?)
            }
        )*
    };
}

impl<'de> de::Deserializer<'de> for Part<'de> {
    type Error = DeError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        match self.text {
            Cow::Borrowed(s) => visitor.visit_borrowed_str(s),
            Cow::Owned(s) => visitor.visit_string(s),
        }
    }

    parse_as! {
        deserialize_i8 => visit_i8, i8, "an integer";
        deserialize_i16 => visit_i16, i16, "an integer";
        deserialize_i32 => visit_i32, i32, "an integer";
        deserialize_i64 => visit_i64, i64, "an integer";
        deserialize_i128 => visit_i128, i128, "an integer";
        deserialize_u8 => visit_u8, u8, "an unsigned integer";
        deserialize_u16 => visit_u16, u16, "an unsigned integer";
        deserialize_u32 => visit_u32, u32, "an unsigned integer";
        deserialize_u64 => visit_u64, u64, "an unsigned integer";
        deserialize_u128 => visit_u128, u128, "an unsigned integer";
        deserialize_f32 => visit_f32, f32, "a number";
        deserialize_f64 => visit_f64, f64, "a number";
        deserialize_char => visit_char, char, "one character";
    }

    fn deserialize_bool<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        let checked = self.kind == Kind::Form && self.text == "on";
        visitor.visit_bool(checked || self.parse("`true` or `false`")?)
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        if self.text.is_empty() {
            visitor.visit_none()
        } else {
            visitor.visit_some(self)
        }
    }

    fn deserialize_unit<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        visitor.visit_unit()
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, DeError> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, DeError> {
        let de: CowStrDeserializer<'de, DeError> = self.text.into_deserializer();
        visitor.visit_enum(de)
    }

    fn deserialize_seq<V: Visitor<'de>>(self, _visitor: V) -> Result<V::Value, DeError> {
        Err(de::Error::custom(
            "a list is not supported here: one value per key",
        ))
    }

    serde::forward_to_deserialize_any! {
        str string bytes byte_buf unit_struct tuple tuple_struct map struct
        identifier ignored_any
    }
}

impl<'de> IntoDeserializer<'de, DeError> for Part<'de> {
    type Deserializer = Self;

    fn into_deserializer(self) -> Self {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Deserialize, PartialEq)]
    #[serde(rename_all = "lowercase")]
    enum Sort {
        Name,
        Age,
    }

    #[derive(Debug, Deserialize, PartialEq)]
    struct Filter<'a> {
        page: u32,
        per_page: Option<u32>,
        q: Option<String>,
        #[serde(borrow)]
        tag: Option<Cow<'a, str>>,
        sort: Option<Sort>,
        active: Option<bool>,
        min: Option<f64>,
    }

    #[test]
    fn fields_are_read_with_their_types() {
        let f: Filter = from_query(
            "page=2&q=caf%C3%A9+au+lait&tag=rust&sort=age&active=true&min=1.5&per_page=",
        )
        .unwrap();
        assert_eq!(
            f,
            Filter {
                page: 2,
                per_page: None,
                q: Some("café au lait".into()),
                tag: Some("rust".into()),
                sort: Some(Sort::Age),
                active: Some(true),
                min: Some(1.5),
            }
        );
        // An encoded value is decoded into a new string, which a `&str`
        // field could not hold.
        let f: Filter = from_query("page=1&tag=rust+lang").unwrap();
        assert_eq!(f.tag.as_deref(), Some("rust lang"));
    }

    #[test]
    fn mistakes_name_the_parameter() {
        let err = |q| from_query::<Filter>(q).unwrap_err().message;
        assert_eq!(err(""), "missing field `page`");
        assert!(
            err("page=x").starts_with("parameter `page`: cannot read \"x\" as an unsigned integer")
        );
        assert!(err("page=1&sort=size").contains("unknown variant `size`"));
        assert!(err("page=1&page=2").contains("duplicate field `page`"));
        assert!(err("page=1&active=yes").contains("`true` or `false`"));
        assert!(err("page=%zz").contains("not followed by two hexadecimal digits"));
    }

    #[test]
    fn lists_are_refused() {
        #[derive(Debug, Deserialize)]
        #[allow(dead_code)]
        struct Tags {
            tag: Vec<String>,
        }
        let err = from_query::<Tags>("tag=a&tag=b").unwrap_err().message;
        assert!(err.contains("one value per key"), "{err}");
    }

    #[test]
    fn pairs_come_in_order_with_those_that_repeat() {
        type Pairs = Vec<(String, String)>;
        let pairs: Pairs = from_query("tag=a&tag=b+c&&x").unwrap();
        let pairs: Vec<_> = pairs.iter().map(|(k, v)| (&**k, &**v)).collect();
        assert_eq!(pairs, [("tag", "a"), ("tag", "b c"), ("x", "")]);
        assert_eq!(from_query::<Pairs>("").unwrap(), []);
        let e = from_query::<Pairs>("a=1&b=%f").unwrap_err();
        assert!(e.encoding, "{e}");
        let numbers: Vec<(Cow<str>, u32)> = from_query("a=1&b=2").unwrap();
        assert_eq!(numbers, [("a".into(), 1), ("b".into(), 2)]);
        assert!(from_query::<Vec<(String, String, String)>>("a=1").is_err());
        assert!(from_query::<Vec<String>>("a=1").is_err());
    }

    #[test]
    fn only_a_form_has_checkboxes() {
        #[derive(Debug, Deserialize)]
        struct Boxes {
            #[serde(default)]
            on: bool,
        }
        let form = |s| from_pairs::<Boxes>(s, Kind::Form).map(|b| b.on);
        assert!(form("on=on").unwrap() && form("on=true").unwrap());
        assert!(!form("on=false").unwrap() && !form("").unwrap());
        let e = form("on=yes").unwrap_err();
        assert!(e.message.starts_with("field `on`: cannot read"), "{e}");
        assert!(from_query::<Boxes>("on=on").is_err());
    }

    #[test]
    fn form_content_types() {
        assert!(is_form("application/x-www-form-urlencoded"));
        assert!(is_form("Application/X-WWW-Form-Urlencoded; charset=UTF-8"));
        assert!(!is_form("multipart/form-data; boundary=x"));
        assert!(!is_form("application/json"));
    }

    #[test]
    fn json_content_types() {
        assert!(is_json("application/json"));
        assert!(is_json("Application/JSON; charset=utf-8"));
        assert!(is_json("application/merge-patch+json"));
        assert!(!is_json("text/json"));
        assert!(!is_json("application/x-www-form-urlencoded"));
        assert!(!is_json("json"));
    }
}
