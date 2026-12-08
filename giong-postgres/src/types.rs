//! Converting between Rust values and PostgreSQL values.
//!
//! | Rust | PostgreSQL |
//! |---|---|
//! | `bool` | `boolean` |
//! | `i16`, `i32`, `i64` | `smallint`, `integer`, `bigint` (any of them, checked for range); `oid` |
//! | `f32`, `f64` | `real`, `double precision` |
//! | `&str`, `String` | `text`, `varchar`, `char(n)`, `name`; as parameters, any type the server can parse from text (`uuid`, `numeric`, `date`, `json`...); as results, any column this table does not list |
//! | `&[u8]`, `Vec<u8>` | `bytea` |
//! | `SystemTime` | `timestamptz` |
//! | `Option<T>` | `NULL` or a value |
//! | `&[T]`, `Vec<T>`, `[T; N]` | a one-dimensional array of what `T` converts to: `integer[]`, `text[]`, `uuid[]`...; as results, `Vec<T>` (`Vec<Option<T>>` when elements may be `NULL`) of any element type `T` reads, borrowing ones (`&str`, `&[u8]`) aside |
//!
//! An array parameter is how a list goes into a statement: write
//! `WHERE id = ANY($1)` and pass `&ids` (a `Vec<i64>` or `&[i64]`); `IN ($1)`
//! takes one value. Arrays of more than one dimension are refused with an
//! error that says what to read instead.
//!
//! Integers convert between the three integer types when the value fits, and
//! fail with an error naming the parameter or column when it does not, so a
//! conversion never loses anything silently.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::error::Error;
pub use crate::protocol::Encoded;

mod array;

/// A PostgreSQL type, identified by its OID.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Type(u32);

macro_rules! types {
    ($($(#[$doc:meta])* $name:ident = $oid:expr, $sql:expr;)*) => {
        impl Type {
            $($(#[$doc])* pub const $name: Type = Type($oid);)*

            /// The type's name in SQL, for the built-in types this crate knows
            /// and their arrays (`integer[]`).
            pub fn name(self) -> Option<&'static str> {
                match self.0 {
                    $($oid => Some($sql),)*
                    _ => array::name(self),
                }
            }
        }
    };
}

types! {
    /// `boolean`
    BOOL = 16, "boolean";
    /// `bytea`
    BYTEA = 17, "bytea";
    /// `"char"`, the one-byte internal type
    CHAR = 18, "\"char\"";
    /// `name`
    NAME = 19, "name";
    /// `bigint`
    INT8 = 20, "bigint";
    /// `smallint`
    INT2 = 21, "smallint";
    /// `integer`
    INT4 = 23, "integer";
    /// `text`
    TEXT = 25, "text";
    /// `oid`
    OID = 26, "oid";
    /// `json`
    JSON = 114, "json";
    /// `real`
    FLOAT4 = 700, "real";
    /// `double precision`
    FLOAT8 = 701, "double precision";
    /// `unknown`, the type of an untyped literal
    UNKNOWN = 705, "unknown";
    /// `character(n)`
    BPCHAR = 1042, "character";
    /// `character varying`
    VARCHAR = 1043, "character varying";
    /// `date`
    DATE = 1082, "date";
    /// `time`
    TIME = 1083, "time";
    /// `timestamp` (without time zone)
    TIMESTAMP = 1114, "timestamp";
    /// `timestamptz`
    TIMESTAMPTZ = 1184, "timestamptz";
    /// `interval`
    INTERVAL = 1186, "interval";
    /// `numeric`
    NUMERIC = 1700, "numeric";
    /// `uuid`
    UUID = 2950, "uuid";
    /// `jsonb`
    JSONB = 3802, "jsonb";
}

impl Type {
    /// The type with this OID.
    pub fn from_oid(oid: u32) -> Self {
        Type(oid)
    }

    /// The OID.
    pub fn oid(self) -> u32 {
        self.0
    }

    /// Whether the text and binary forms of this type are the same UTF-8
    /// bytes.
    fn is_text(self) -> bool {
        matches!(
            self,
            Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME | Type::UNKNOWN
        )
    }

    /// Whether results of this type are asked for in binary. The rest come as
    /// text, so that any column can be read as a string.
    pub(crate) fn binary_result(self) -> bool {
        matches!(
            self,
            Type::BOOL
                | Type::BYTEA
                | Type::INT2
                | Type::INT4
                | Type::INT8
                | Type::OID
                | Type::FLOAT4
                | Type::FLOAT8
                | Type::TIMESTAMPTZ
        )
    }
}

impl std::fmt::Display for Type {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.name() {
            Some(name) => f.write_str(name),
            None => write!(f, "type with OID {}", self.0),
        }
    }
}

impl std::fmt::Debug for Type {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Type({self})")
    }
}

/// The format a value arrived in.
///
/// These are the only two formats of PostgreSQL's protocol, so the enum is
/// complete: a `match` on it needs no wildcard arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// Text, as `psql` shows it.
    Text,
    /// PostgreSQL's binary format for the type.
    Binary,
}

// ----------------------------------------------------------------- ToSql

/// A Rust value that can be a statement parameter.
///
/// The server says which type each parameter has (from the SQL, as if the
/// parameter were an untyped literal); `to_sql` appends the value in that
/// type's binary format or as text, and says which. Implement it for your own
/// types by delegating to one of the implementations here.
pub trait ToSql {
    /// Appends the value for a parameter of type `ty` to `out`.
    ///
    /// Return an error made with [`Error::conversion`] when the value cannot
    /// be a `ty`; it is reported with the parameter's number.
    fn to_sql(&self, ty: Type, out: &mut Vec<u8>) -> Result<Encoded, Error>;
}

fn wrong_param(rust: &str, ty: Type, instead: &str) -> Error {
    Error::conversion(format!(
        "{} cannot be {}{instead}",
        crate::text::a(rust),
        crate::text::a(&ty.to_string())
    ))
}

/// What to pass instead for a parameter of type `ty`.
fn suggestion(ty: Type) -> &'static str {
    match ty {
        Type::BOOL => "; pass a bool",
        Type::INT2 | Type::INT4 | Type::INT8 | Type::OID => "; pass an i16, i32 or i64",
        Type::FLOAT4 => "; pass an f32",
        Type::FLOAT8 => "; pass an f64 or f32",
        Type::BYTEA => "; pass a &[u8] or Vec<u8>",
        Type::TIMESTAMPTZ => "; pass a SystemTime or a string such as \"2026-01-31 12:00:00+00\"",
        t if t.is_text() => "; pass a &str or String",
        t if matches!(array::shape(t), array::Shape::Array(_)) => {
            "; pass a slice or Vec of the element type, such as &[i64] or Vec<String>"
        }
        _ => "; pass the value as a &str in the type's text form, or cast the parameter in SQL",
    }
}

fn put_int(v: i64, rust: &str, ty: Type, out: &mut Vec<u8>) -> Result<Encoded, Error> {
    let range = |name: &str| {
        Error::conversion(format!(
            "{v} does not fit in {}; change the column type or pass a smaller value",
            crate::text::a(name)
        ))
    };
    match ty {
        Type::INT2 => {
            let v = i16::try_from(v).map_err(|_| range("smallint"))?;
            out.extend_from_slice(&v.to_be_bytes());
        }
        Type::INT4 => {
            let v = i32::try_from(v).map_err(|_| range("integer"))?;
            out.extend_from_slice(&v.to_be_bytes());
        }
        Type::INT8 => out.extend_from_slice(&v.to_be_bytes()),
        Type::OID => {
            let v = u32::try_from(v).map_err(|_| range("oid"))?;
            out.extend_from_slice(&v.to_be_bytes());
        }
        // Exact in text; the server rounds for the float types as it would a
        // literal.
        Type::NUMERIC | Type::FLOAT4 | Type::FLOAT8 => {
            out.extend_from_slice(v.to_string().as_bytes());
            return Ok(Encoded::Text);
        }
        _ => return Err(wrong_param(rust, ty, suggestion(ty))),
    }
    Ok(Encoded::Binary)
}

macro_rules! int_to_sql {
    ($($t:ty),*) => {$(
        impl ToSql for $t {
            fn to_sql(&self, ty: Type, out: &mut Vec<u8>) -> Result<Encoded, Error> {
                put_int(i64::from(*self), stringify!($t), ty, out)
            }
        }
    )*};
}

int_to_sql!(i16, i32, i64);

impl ToSql for f64 {
    fn to_sql(&self, ty: Type, out: &mut Vec<u8>) -> Result<Encoded, Error> {
        match ty {
            Type::FLOAT8 => out.extend_from_slice(&self.to_bits().to_be_bytes()),
            Type::FLOAT4 => {
                let narrow = *self as f32;
                if f64::from(narrow) != *self && !self.is_nan() {
                    return Err(Error::conversion(format!(
                        "{self} cannot be stored in a real without losing precision; \
                         pass an f32, or make the column double precision"
                    )));
                }
                out.extend_from_slice(&narrow.to_bits().to_be_bytes());
            }
            Type::NUMERIC => return put_float_text(*self, out),
            _ => return Err(wrong_param("f64", ty, suggestion(ty))),
        }
        Ok(Encoded::Binary)
    }
}

impl ToSql for f32 {
    fn to_sql(&self, ty: Type, out: &mut Vec<u8>) -> Result<Encoded, Error> {
        match ty {
            Type::FLOAT4 => out.extend_from_slice(&self.to_bits().to_be_bytes()),
            Type::FLOAT8 => out.extend_from_slice(&f64::from(*self).to_bits().to_be_bytes()),
            Type::NUMERIC => return put_float_text(f64::from(*self), out),
            _ => return Err(wrong_param("f32", ty, suggestion(ty))),
        }
        Ok(Encoded::Binary)
    }
}

/// A float as `numeric` text; Rust prints the shortest form that reads back
/// as the same float.
fn put_float_text(v: f64, out: &mut Vec<u8>) -> Result<Encoded, Error> {
    let text = if v.is_nan() {
        "NaN".to_owned()
    } else if v.is_infinite() {
        if v > 0.0 { "Infinity" } else { "-Infinity" }.to_owned()
    } else {
        v.to_string()
    };
    out.extend_from_slice(text.as_bytes());
    Ok(Encoded::Text)
}

impl ToSql for bool {
    fn to_sql(&self, ty: Type, out: &mut Vec<u8>) -> Result<Encoded, Error> {
        if ty != Type::BOOL {
            return Err(wrong_param("bool", ty, suggestion(ty)));
        }
        out.push(*self as u8);
        Ok(Encoded::Binary)
    }
}

impl ToSql for str {
    fn to_sql(&self, ty: Type, out: &mut Vec<u8>) -> Result<Encoded, Error> {
        if ty == Type::BYTEA {
            return Err(wrong_param("string", ty, "; pass a &[u8] or Vec<u8>"));
        }
        crate::protocol::check_text("a string parameter", self)?;
        out.extend_from_slice(self.as_bytes());
        // For text types both forms are the same bytes; for the others the
        // server parses the text as it would a literal.
        Ok(if ty.is_text() {
            Encoded::Binary
        } else {
            Encoded::Text
        })
    }
}

impl ToSql for String {
    fn to_sql(&self, ty: Type, out: &mut Vec<u8>) -> Result<Encoded, Error> {
        self.as_str().to_sql(ty, out)
    }
}

impl ToSql for [u8] {
    fn to_sql(&self, ty: Type, out: &mut Vec<u8>) -> Result<Encoded, Error> {
        if ty != Type::BYTEA {
            return Err(wrong_param("byte slice", ty, suggestion(ty)));
        }
        out.extend_from_slice(self);
        Ok(Encoded::Binary)
    }
}

impl ToSql for Vec<u8> {
    fn to_sql(&self, ty: Type, out: &mut Vec<u8>) -> Result<Encoded, Error> {
        self.as_slice().to_sql(ty, out)
    }
}

impl<const N: usize> ToSql for [u8; N] {
    fn to_sql(&self, ty: Type, out: &mut Vec<u8>) -> Result<Encoded, Error> {
        self.as_slice().to_sql(ty, out)
    }
}

/// Microseconds between the Unix epoch and PostgreSQL's, 2000-01-01 UTC.
const PG_EPOCH_MICROS: i64 = 946_684_800_000_000;

impl ToSql for SystemTime {
    fn to_sql(&self, ty: Type, out: &mut Vec<u8>) -> Result<Encoded, Error> {
        if ty != Type::TIMESTAMPTZ {
            let instead = if ty == Type::TIMESTAMP {
                "; a timestamp without time zone has no fixed moment: make the column \
                 timestamptz, or pass the wall-clock time as a string"
            } else {
                suggestion(ty)
            };
            return Err(wrong_param("SystemTime", ty, instead));
        }
        let unix_micros = match self.duration_since(UNIX_EPOCH) {
            Ok(after) => i64::try_from(after.as_micros()).ok(),
            Err(before) => i64::try_from(before.duration().as_micros())
                .ok()
                .map(|m| -m),
        };
        let micros = unix_micros
            .and_then(|m| m.checked_sub(PG_EPOCH_MICROS))
            .ok_or_else(|| Error::conversion(format!("{self:?} is out of timestamptz's range")))?;
        out.extend_from_slice(&micros.to_be_bytes());
        Ok(Encoded::Binary)
    }
}

impl<T: ToSql> ToSql for Option<T> {
    fn to_sql(&self, ty: Type, out: &mut Vec<u8>) -> Result<Encoded, Error> {
        match self {
            Some(v) => v.to_sql(ty, out),
            None => Ok(Encoded::Null),
        }
    }
}

impl<T: ToSql> ToSql for [T] {
    fn to_sql(&self, ty: Type, out: &mut Vec<u8>) -> Result<Encoded, Error> {
        array::to_sql(self, ty, out)
    }
}

impl<T: ToSql> ToSql for Vec<T> {
    fn to_sql(&self, ty: Type, out: &mut Vec<u8>) -> Result<Encoded, Error> {
        array::to_sql(self, ty, out)
    }
}

impl<T: ToSql, const N: usize> ToSql for [T; N] {
    fn to_sql(&self, ty: Type, out: &mut Vec<u8>) -> Result<Encoded, Error> {
        array::to_sql(self, ty, out)
    }
}

impl<T: ToSql + ?Sized> ToSql for &T {
    fn to_sql(&self, ty: Type, out: &mut Vec<u8>) -> Result<Encoded, Error> {
        (**self).to_sql(ty, out)
    }
}

impl<T: ToSql + ?Sized> ToSql for Box<T> {
    fn to_sql(&self, ty: Type, out: &mut Vec<u8>) -> Result<Encoded, Error> {
        (**self).to_sql(ty, out)
    }
}

// --------------------------------------------------------------- FromSql

/// A Rust value that a column can be read as, with
/// [`Row::get`](crate::Row::get).
///
/// `'a` is the lifetime of the row, so that `&str` and `&[u8]` can borrow
/// from it without copying.
///
/// **Which format a column arrives in** depends on its type alone, not on
/// the Rust type it is read as: `boolean`, `bytea`, `smallint`, `integer`,
/// `bigint`, `oid`, `real`, `double precision` and `timestamptz` come in
/// binary, and every other type (`uuid`, `numeric`, `date`, `jsonb`, enums,
/// arrays...) as text, as `psql` would show it. An implementation for one of
/// those types reads the text, and should still check `format` and refuse
/// the format it does not handle with [`Error::conversion`], rather than
/// assume it, so that a value in another format is an error and never a
/// wrong value.
///
/// **An array's elements** come to `from_sql` as text, each with the
/// element's type (`integer` for an `integer[]`), whatever format the
/// element type has as a column: the implementations here read the text of
/// their types too, and one for your own type that may sit in an array should
/// accept text.
///
/// This list is part of the API: within 1.x no type moves from text to
/// binary, so an implementation written for a type that arrives as text
/// keeps receiving text. Faster decoding for more types, when it comes,
/// comes as new Rust types read in binary, not as a new format for these.
///
/// ```
/// use giong_postgres::types::Format;
/// use giong_postgres::{Error, FromSql, Type};
///
/// /// A `uuid` column, kept as its text.
/// struct Uuid(String);
///
/// impl<'a> FromSql<'a> for Uuid {
///     fn from_sql(ty: Type, format: Format, raw: &'a [u8]) -> Result<Self, Error> {
///         if ty != Type::UUID || format != Format::Text {
///             return Err(Error::conversion(format!("expected uuid as text, got {ty} as {format:?}")));
///         }
///         let text = std::str::from_utf8(raw).map_err(|_| Error::conversion("uuid is not UTF-8"))?;
///         Ok(Uuid(text.to_owned()))
///     }
/// }
/// ```
pub trait FromSql<'a>: Sized {
    /// Converts a value that is not `NULL`, of type `ty`, in `format`.
    ///
    /// Return an error made with [`Error::conversion`] saying why the value
    /// cannot be converted; it is reported with the column's name.
    fn from_sql(ty: Type, format: Format, raw: &'a [u8]) -> Result<Self, Error>;

    /// Converts `NULL`. The default refuses it.
    fn from_null(ty: Type) -> Result<Self, Error> {
        let _ = ty;
        Err(Error::conversion(format!(
            "the value is NULL; read it as Option<{}>",
            crate::text::rust_name::<Self>()
        )))
    }
}

/// What to read a column of type `ty` as.
fn read_as(ty: Type) -> &'static str {
    match ty {
        Type::BOOL => "; read it as bool",
        Type::INT2 | Type::INT4 | Type::INT8 => "; read it as i16, i32 or i64",
        Type::OID => "; read it as i64",
        Type::FLOAT4 => "; read it as f32 or f64",
        Type::FLOAT8 => "; read it as f64",
        Type::BYTEA => "; read it as Vec<u8> or &[u8]",
        Type::TIMESTAMPTZ => "; read it as SystemTime, or cast it to text in SQL",
        t if matches!(array::shape(t), array::Shape::Array(_)) => {
            "; read it as a Vec of the element type, such as Vec<i64> or Vec<Option<String>>"
        }
        _ => "; read it as String or &str",
    }
}

fn wrong_column<T>(ty: Type) -> Error {
    Error::conversion(format!(
        "{} cannot be read as {}{}",
        crate::text::a(&ty.to_string()),
        crate::text::rust_name::<T>(),
        read_as(ty)
    ))
}

fn fixed<const N: usize>(raw: &[u8], ty: Type) -> Result<[u8; N], Error> {
    raw.try_into().map_err(|_| {
        Error::conversion(format!(
            "the server sent {} bytes for {}, which has {N}",
            raw.len(),
            crate::text::a(&ty.to_string())
        ))
    })
}

fn get_int(ty: Type, format: Format, raw: &[u8]) -> Option<Result<i64, Error>> {
    if format == Format::Text {
        // An array's element (integer columns arrive in binary).
        return match ty {
            Type::INT2 | Type::INT4 | Type::INT8 | Type::OID => Some(parse_text(raw, ty)),
            _ => None,
        };
    }
    Some(match ty {
        Type::INT2 => fixed::<2>(raw, ty).map(|b| i64::from(i16::from_be_bytes(b))),
        Type::INT4 => fixed::<4>(raw, ty).map(|b| i64::from(i32::from_be_bytes(b))),
        Type::INT8 => fixed::<8>(raw, ty).map(i64::from_be_bytes),
        Type::OID => fixed::<4>(raw, ty).map(|b| i64::from(u32::from_be_bytes(b))),
        _ => return None,
    })
}

macro_rules! int_from_sql {
    ($($t:ty),*) => {$(
        impl<'a> FromSql<'a> for $t {
            fn from_sql(ty: Type, format: Format, raw: &'a [u8]) -> Result<Self, Error> {
                let v = get_int(ty, format, raw).ok_or_else(|| wrong_column::<$t>(ty))??;
                <$t>::try_from(v).map_err(|_| {
                    Error::conversion(format!(
                        "{v} does not fit in an {}; read it as i64", stringify!($t)
                    ))
                })
            }
        }
    )*};
}

int_from_sql!(i16, i32, i64);

/// A number in its text form, as an array's elements arrive.
fn parse_text<T: std::str::FromStr>(raw: &[u8], ty: Type) -> Result<T, Error> {
    std::str::from_utf8(raw)
        .ok()
        .and_then(|text| text.parse().ok())
        .ok_or_else(|| {
            Error::conversion(format!(
                "the server sent {:?} for {}, which does not read as one",
                String::from_utf8_lossy(raw),
                crate::text::a(&ty.to_string())
            ))
        })
}

impl<'a> FromSql<'a> for f64 {
    fn from_sql(ty: Type, format: Format, raw: &'a [u8]) -> Result<Self, Error> {
        match (ty, format) {
            // An array's elements arrive as text: `1.5`, `NaN`, `-Infinity`.
            (Type::FLOAT8, Format::Text) => parse_text(raw, ty),
            (Type::FLOAT4, Format::Text) => parse_text::<f32>(raw, ty).map(f64::from),
            (Type::FLOAT8, Format::Binary) => {
                Ok(f64::from_bits(u64::from_be_bytes(fixed(raw, ty)?)))
            }
            (Type::FLOAT4, Format::Binary) => Ok(f64::from(f32::from_bits(u32::from_be_bytes(
                fixed(raw, ty)?,
            )))),
            _ => Err(wrong_column::<f64>(ty)),
        }
    }
}

impl<'a> FromSql<'a> for f32 {
    fn from_sql(ty: Type, format: Format, raw: &'a [u8]) -> Result<Self, Error> {
        match (ty, format) {
            (Type::FLOAT4, Format::Binary) => {
                Ok(f32::from_bits(u32::from_be_bytes(fixed(raw, ty)?)))
            }
            (Type::FLOAT4, Format::Text) => parse_text(raw, ty),
            (Type::FLOAT8, _) => Err(Error::conversion(
                "a double precision cannot be read as f32 without losing precision; read it as f64",
            )),
            _ => Err(wrong_column::<f32>(ty)),
        }
    }
}

impl<'a> FromSql<'a> for bool {
    fn from_sql(ty: Type, format: Format, raw: &'a [u8]) -> Result<Self, Error> {
        match (ty, format, raw) {
            (Type::BOOL, Format::Binary, _) => Ok(fixed::<1>(raw, ty)?[0] != 0),
            // An array's elements arrive as text.
            (Type::BOOL, Format::Text, b"t") => Ok(true),
            (Type::BOOL, Format::Text, b"f") => Ok(false),
            (Type::BOOL, Format::Text, _) => parse_text(raw, ty),
            _ => Err(wrong_column::<bool>(ty)),
        }
    }
}

impl<'a> FromSql<'a> for &'a str {
    fn from_sql(ty: Type, format: Format, raw: &'a [u8]) -> Result<Self, Error> {
        if format != Format::Text && !ty.is_text() {
            return Err(wrong_column::<&str>(ty));
        }
        std::str::from_utf8(raw)
            .map_err(|_| Error::conversion(format!("the {ty} value is not valid UTF-8")))
    }
}

impl<'a> FromSql<'a> for String {
    fn from_sql(ty: Type, format: Format, raw: &'a [u8]) -> Result<Self, Error> {
        if format != Format::Text && !ty.is_text() {
            return Err(wrong_column::<String>(ty));
        }
        <&str>::from_sql(ty, format, raw).map(str::to_owned)
    }
}

impl<'a> FromSql<'a> for &'a [u8] {
    fn from_sql(ty: Type, format: Format, raw: &'a [u8]) -> Result<Self, Error> {
        if (ty, format) != (Type::BYTEA, Format::Binary) {
            return Err(wrong_column::<&[u8]>(ty));
        }
        Ok(raw)
    }
}

impl<'a> FromSql<'a> for Vec<u8> {
    fn from_sql(ty: Type, format: Format, raw: &'a [u8]) -> Result<Self, Error> {
        if (ty, format) == (Type::BYTEA, Format::Text) {
            // An array's element, in `bytea_output = hex`: `\x00ff`.
            return bytea_hex(raw);
        }
        <&[u8]>::from_sql(ty, format, raw).map(<[u8]>::to_vec)
    }
}

/// The bytes of a `bytea` in its hex text form, `\x00ff`.
fn bytea_hex(raw: &[u8]) -> Result<Vec<u8>, Error> {
    let hex = raw.strip_prefix(br"\x").ok_or_else(|| {
        Error::conversion(
            "the bytea is not in hex form (the session's bytea_output is escape); run SET \
             bytea_output = hex, or Config::param(\"bytea_output\", \"hex\")",
        )
    })?;
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    if hex.len() % 2 != 0 {
        return Err(Error::conversion(
            "the bytea's hex form has an odd number of digits",
        ));
    }
    hex.chunks_exact(2)
        .map(|pair| Some(digit(pair[0])? << 4 | digit(pair[1])?))
        .collect::<Option<Vec<u8>>>()
        .ok_or_else(|| {
            Error::conversion("the bytea's hex form holds a character that is not a hex digit")
        })
}

impl<'a> FromSql<'a> for SystemTime {
    fn from_sql(ty: Type, format: Format, raw: &'a [u8]) -> Result<Self, Error> {
        let micros = match (ty, format) {
            (Type::TIMESTAMPTZ, Format::Binary) => i64::from_be_bytes(fixed(raw, ty)?),
            // An array's element.
            (Type::TIMESTAMPTZ, Format::Text) => return timestamptz_text(raw),
            _ => return Err(wrong_column::<SystemTime>(ty)),
        };
        if micros == i64::MAX || micros == i64::MIN {
            return Err(Error::conversion(
                "the timestamptz is infinity or -infinity, which SystemTime cannot hold; \
                 read it as Option and use NULL instead, or filter it out in SQL",
            ));
        }
        let unix = micros
            .checked_add(PG_EPOCH_MICROS)
            .ok_or_else(|| Error::conversion("the timestamptz is out of SystemTime's range"))?;
        let t = if unix >= 0 {
            UNIX_EPOCH.checked_add(Duration::from_micros(unix as u64))
        } else {
            UNIX_EPOCH.checked_sub(Duration::from_micros(unix.unsigned_abs()))
        };
        t.ok_or_else(|| Error::conversion("the timestamptz is out of SystemTime's range"))
    }
}

/// A one-dimensional array, its elements read as `T` from their text (see
/// the [module](self)).
impl<'a, T: for<'b> FromSql<'b>> FromSql<'a> for Vec<T> {
    fn from_sql(ty: Type, format: Format, raw: &'a [u8]) -> Result<Self, Error> {
        array::from_sql(ty, format, raw)
    }
}

/// A `timestamptz` in its text form, as an array's elements arrive, in the
/// ISO date style: `2026-01-31 12:00:00.123456+05:30`.
fn timestamptz_text(raw: &[u8]) -> Result<SystemTime, Error> {
    let text = std::str::from_utf8(raw).unwrap_or("");
    if text == "infinity" || text == "-infinity" {
        return Err(Error::conversion(
            "the timestamptz is infinity or -infinity, which SystemTime cannot hold; filter it \
             out in SQL",
        ));
    }
    let unix_micros = iso_micros(text).ok_or_else(|| {
        Error::conversion(format!(
            "the timestamptz {text:?} is not in the ISO date style this crate reads in arrays; \
             run SET DateStyle = ISO (or Config::param(\"DateStyle\", \"ISO\")), or read \
             the array as Vec<String>"
        ))
    })?;
    let t = if unix_micros >= 0 {
        UNIX_EPOCH.checked_add(Duration::from_micros(unix_micros as u64))
    } else {
        UNIX_EPOCH.checked_sub(Duration::from_micros(unix_micros.unsigned_abs()))
    };
    t.ok_or_else(|| Error::conversion("the timestamptz is out of SystemTime's range"))
}

/// Microseconds since the Unix epoch of an ISO `timestamptz`, `None` when
/// it is not one.
fn iso_micros(text: &str) -> Option<i64> {
    let (text, bc) = match text.strip_suffix(" BC") {
        Some(t) => (t, true),
        None => (text, false),
    };
    let (date, rest) = text.split_once(' ')?;
    let mut date_parts = date.splitn(3, '-');
    let year: i64 = number(date_parts.next()?)?;
    let month: i64 = number(date_parts.next()?)?;
    let day: i64 = number(date_parts.next()?)?;
    // The offset starts at the first sign after the time.
    let sign_at = rest.find(['+', '-'])?;
    let (time, offset) = rest.split_at(sign_at);
    let mut time_parts = time.splitn(3, ':');
    let hour: i64 = number(time_parts.next()?)?;
    let minute: i64 = number(time_parts.next()?)?;
    let seconds = time_parts.next()?;
    let (second, fraction) = seconds.split_once('.').unwrap_or((seconds, ""));
    let second: i64 = number(second)?;
    let micros = if fraction.is_empty() {
        0
    } else {
        if fraction.len() > 6 {
            return None;
        }
        number::<i64>(fraction)? * 10i64.pow(6 - fraction.len() as u32)
    };
    let negative = offset.starts_with('-');
    let mut offset_parts = offset[1..].splitn(3, ':');
    // Each part is bounded before it is multiplied, so that no text can
    // overflow the arithmetic (PostgreSQL's offsets stay within 16 hours).
    let part = |text: Option<&str>, max: i64| match text {
        None => Some(0),
        Some(t) => number::<i64>(t).filter(|n| *n <= max),
    };
    let mut offset_secs = part(offset_parts.next(), 24)? * 3600
        + part(offset_parts.next(), 59)? * 60
        + part(offset_parts.next(), 59)?;
    if negative {
        offset_secs = -offset_secs;
    }
    // PostgreSQL's timestamps end in 294276 AD and begin in 4713 BC; a year
    // far outside them is not one the server sent, and would overflow the
    // count of days.
    if !(1..=300_000).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 24
        || minute > 59
        || second > 60
    {
        return None;
    }
    // Year 1 BC is year 0 in the proleptic Gregorian count.
    let year = if bc { 1 - year } else { year };
    let days = days_from_civil(year, month, day);
    let secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second - offset_secs)?;
    secs.checked_mul(1_000_000)?.checked_add(micros)
}

fn number<T: std::str::FromStr>(digits: &str) -> Option<T> {
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Days since 1970-01-01 of a date in the proleptic Gregorian calendar
/// (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_from_march = (month + 9) % 12;
    let day_of_year = (153 * month_from_march + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

impl<'a, T: FromSql<'a>> FromSql<'a> for Option<T> {
    fn from_sql(ty: Type, format: Format, raw: &'a [u8]) -> Result<Self, Error> {
        T::from_sql(ty, format, raw).map(Some)
    }

    fn from_null(_: Type) -> Result<Self, Error> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enc(v: &dyn ToSql, ty: Type) -> Result<(Encoded, Vec<u8>), Error> {
        let mut out = Vec::new();
        v.to_sql(ty, &mut out).map(|e| (e, out))
    }

    #[test]
    fn integers_convert_when_they_fit() {
        assert_eq!(
            enc(&7i64, Type::INT4).unwrap(),
            (Encoded::Binary, vec![0, 0, 0, 7])
        );
        assert_eq!(enc(&7i16, Type::INT8).unwrap().1, 7i64.to_be_bytes());
        assert_eq!(
            enc(&7i32, Type::NUMERIC).unwrap(),
            (Encoded::Text, b"7".to_vec())
        );
        let e = enc(&3_000_000_000i64, Type::INT4).unwrap_err();
        assert!(e.to_string().contains("does not fit in an integer"), "{e}");
        let e = enc(&1i32, Type::TEXT).unwrap_err();
        assert!(e.to_string().contains("pass a &str"), "{e}");

        assert_eq!(
            i16::from_sql(Type::INT8, Format::Binary, &7i64.to_be_bytes()).unwrap(),
            7
        );
        let e = i16::from_sql(Type::INT8, Format::Binary, &70_000i64.to_be_bytes()).unwrap_err();
        assert!(e.to_string().contains("read it as i64"), "{e}");
        assert!(i32::from_sql(Type::INT4, Format::Binary, &[0, 0, 7]).is_err());
        assert!(i32::from_sql(Type::TEXT, Format::Text, b"7").is_err());
    }

    #[test]
    fn floats_never_lose_precision_silently() {
        assert!(enc(&0.5f64, Type::FLOAT4).is_ok());
        assert!(enc(&0.1f64, Type::FLOAT4).is_err());
        assert_eq!(enc(&0.1f64, Type::NUMERIC).unwrap().1, b"0.1");
        assert_eq!(
            enc(&f64::NEG_INFINITY, Type::NUMERIC).unwrap().1,
            b"-Infinity"
        );
        let bits = 1.5f32.to_bits().to_be_bytes();
        assert_eq!(
            f64::from_sql(Type::FLOAT4, Format::Binary, &bits).unwrap(),
            1.5
        );
        assert!(f32::from_sql(
            Type::FLOAT8,
            Format::Binary,
            &1.5f64.to_bits().to_be_bytes()
        )
        .is_err());
    }

    #[test]
    fn strings_go_as_text_to_types_the_server_parses() {
        assert_eq!(enc(&"abc", Type::TEXT).unwrap().0, Encoded::Binary);
        assert_eq!(
            enc(&"6c1b0a3e-0000-4000-8000-000000000000", Type::UUID)
                .unwrap()
                .0,
            Encoded::Text
        );
        assert!(enc(&"abc", Type::BYTEA).is_err());
        assert!(enc(&"a\0c", Type::TEXT).is_err());
        assert_eq!(
            <&str>::from_sql(Type::UUID, Format::Text, b"x").unwrap(),
            "x"
        );
        assert!(String::from_sql(Type::INT4, Format::Binary, &[0, 0, 0, 1]).is_err());
        assert!(String::from_sql(Type::TEXT, Format::Text, &[0xff]).is_err());
    }

    #[test]
    fn timestamps_round_trip() {
        let t = UNIX_EPOCH + Duration::from_micros(1_767_225_600_123_456);
        let (how, bytes) = enc(&t, Type::TIMESTAMPTZ).unwrap();
        assert_eq!(how, Encoded::Binary);
        assert_eq!(
            SystemTime::from_sql(Type::TIMESTAMPTZ, Format::Binary, &bytes).unwrap(),
            t
        );
        let before = UNIX_EPOCH - Duration::from_secs(86_400 * 365 * 40);
        let (_, bytes) = enc(&before, Type::TIMESTAMPTZ).unwrap();
        assert_eq!(
            SystemTime::from_sql(Type::TIMESTAMPTZ, Format::Binary, &bytes).unwrap(),
            before
        );
        // 2000-01-01 is zero.
        let (_, bytes) = enc(
            &(UNIX_EPOCH + Duration::from_secs(946_684_800)),
            Type::TIMESTAMPTZ,
        )
        .unwrap();
        assert_eq!(bytes, [0; 8]);
        assert!(
            SystemTime::from_sql(Type::TIMESTAMPTZ, Format::Binary, &i64::MAX.to_be_bytes())
                .is_err()
        );
        assert!(enc(&t, Type::TIMESTAMP)
            .unwrap_err()
            .to_string()
            .contains("timestamptz"));
    }

    #[test]
    fn null_needs_an_option() {
        assert_eq!(enc(&None::<i32>, Type::INT4).unwrap().0, Encoded::Null);
        assert_eq!(Option::<i32>::from_null(Type::INT4).unwrap(), None);
        let e = i32::from_null(Type::INT4).unwrap_err();
        assert!(e.to_string().contains("Option<i32>"), "{e}");
    }

    #[test]
    fn array_elements_are_read_from_text() {
        assert_eq!(i16::from_sql(Type::INT2, Format::Text, b"-7").unwrap(), -7);
        assert_eq!(
            i64::from_sql(Type::OID, Format::Text, b"4000000000").unwrap(),
            4_000_000_000
        );
        assert!(i32::from_sql(Type::INT4, Format::Text, b"x").is_err());
        assert!(i32::from_sql(Type::TEXT, Format::Text, b"7").is_err());
        assert_eq!(
            f32::from_sql(Type::FLOAT4, Format::Text, b"1.5").unwrap(),
            1.5
        );
        assert!(bool::from_sql(Type::BOOL, Format::Text, b"x").is_err());
        assert_eq!(
            Vec::<u8>::from_sql(Type::BYTEA, Format::Text, b"\\x0aFF").unwrap(),
            [10, 255]
        );
        assert!(Vec::<u8>::from_sql(Type::BYTEA, Format::Text, b"\\x0").is_err());
        assert!(Vec::<u8>::from_sql(Type::BYTEA, Format::Text, b"abc").is_err());
        assert!(<&[u8]>::from_sql(Type::BYTEA, Format::Text, b"\\x00").is_err());
    }

    #[test]
    fn timestamptz_text_is_read_in_the_iso_style() {
        let at =
            |text: &str| SystemTime::from_sql(Type::TIMESTAMPTZ, Format::Text, text.as_bytes());
        let t = UNIX_EPOCH + Duration::from_micros(1_767_225_600_123_456);
        assert_eq!(at("2026-01-01 00:00:00.123456+00").unwrap(), t);
        assert_eq!(at("2026-01-01 05:30:00.123456+05:30").unwrap(), t);
        assert_eq!(at("2025-12-31 21:00:00.123456-03").unwrap(), t);
        assert_eq!(at("1970-01-01 00:00:00+00").unwrap(), UNIX_EPOCH);
        assert_eq!(
            at("2000-01-01 00:00:00.5+00").unwrap(),
            UNIX_EPOCH + Duration::from_millis(946_684_800_500)
        );
        assert_eq!(
            at("1969-12-31 23:59:59+00").unwrap(),
            UNIX_EPOCH - Duration::from_secs(1)
        );
        assert!(at("infinity").is_err());
        let e = at("Thu Jan 01 00:00:00 2026 UTC").unwrap_err();
        assert!(e.to_string().contains("DateStyle"), "{e}");
        assert!(at("2026-13-01 00:00:00+00").is_err());
        assert!(at("2026-01-01 00:00:00.1234567+00").is_err());
        // Found by the array fuzz target: years and offsets that would
        // overflow are refused, not a panic.
        assert!(at("999999999999999498-01-01 05:30:00.599+0").is_err());
        assert!(at("2026-01-01 00:00:00+9999999999999999").is_err());
        assert!(at("2026-01-01 00:00:00+00:9999999999999999").is_err());
        // A year far ahead still reads; one every platform's SystemTime
        // holds (Windows' ends in 30828).
        assert!(at("9999-12-31 23:59:59+00").is_ok());
    }

    #[test]
    fn types_have_names() {
        assert_eq!(Type::from_oid(1007).to_string(), "integer[]");
        assert_eq!(Type::INT4.to_string(), "integer");
        assert_eq!(Type::from_oid(99999).to_string(), "type with OID 99999");
    }
}
