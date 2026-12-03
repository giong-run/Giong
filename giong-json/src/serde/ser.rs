//! Writing any `Serialize` value as JSON text, straight into a `String`.

use ::serde::ser::{self, Impossible, Serialize};

use crate::number::{write_f32_bytes, write_f64_bytes, write_u64_bytes};
use crate::write::{write_escaped_bytes, write_str_bytes};
use crate::{Error, ErrorKind};

/// The newtype name a [`Number`](crate::Number) kept as text is written
/// under, so that this serializer writes its text as it is.
pub(crate) const NUMBER_TOKEN: &str = "$giong_json::Number";

/// Writes JSON into `out`, compact or (`PRETTY`) indented by two spaces
/// per level. Everything written is UTF-8. `PRETTY` is a constant so that
/// the compact writer carries no indenting branches.
pub(crate) struct Ser<'o, const PRETTY: bool> {
    out: &'o mut Vec<u8>,
    depth: usize,
}

impl<'o, const PRETTY: bool> Ser<'o, PRETTY> {
    pub(crate) fn new(out: &'o mut Vec<u8>) -> Ser<'o, PRETTY> {
        Ser { out, depth: 0 }
    }

    #[inline]
    fn indent(&mut self) {
        self.out.push(b'\n');
        for _ in 0..self.depth {
            self.out.extend_from_slice(b"  ");
        }
    }

    /// Opens an array or object; `empty`: it is known to have no items.
    #[inline]
    fn open(&mut self, bracket: u8, empty: bool) -> Compound<'_, 'o, PRETTY> {
        self.out.push(bracket);
        if PRETTY {
            self.depth += 1;
        }
        Compound {
            ser: self,
            first: true,
            empty,
        }
    }

    #[inline]
    fn i64(&mut self, n: i64) {
        if n < 0 {
            self.out.push(b'-');
        }
        write_u64_bytes(self.out, n.unsigned_abs());
    }
}

fn unwritable(detail: &'static str) -> Error {
    Error::unplaced(ErrorKind::Unwritable, detail)
}

/// An array or object being written.
pub(crate) struct Compound<'s, 'o, const PRETTY: bool> {
    ser: &'s mut Ser<'o, PRETTY>,
    first: bool,
    /// Known to be empty from its length: closes on the same line.
    empty: bool,
}

impl<const PRETTY: bool> Compound<'_, '_, PRETTY> {
    /// The comma and line break before an item or a key.
    #[inline]
    fn next(&mut self) {
        if !self.first {
            self.ser.out.push(b',');
        }
        self.first = false;
        if PRETTY {
            self.ser.indent();
        }
    }

    #[inline]
    fn close(self, bracket: u8) {
        if PRETTY {
            self.ser.depth -= 1;
        }
        if PRETTY && !self.first && !self.empty {
            self.ser.indent();
        }
        self.ser.out.push(bracket);
    }

    #[inline]
    fn colon(&mut self) {
        self.ser
            .out
            .extend_from_slice(if PRETTY { b": " } else { b":" });
    }

    #[inline]
    fn key(&mut self, key: &str) {
        self.next();
        write_str_bytes(self.ser.out, key);
        self.colon();
    }
}

impl<'s, 'o, const PRETTY: bool> ser::Serializer for &'s mut Ser<'o, PRETTY> {
    type Ok = ();
    type Error = Error;
    type SerializeSeq = Compound<'s, 'o, PRETTY>;
    type SerializeTuple = Compound<'s, 'o, PRETTY>;
    type SerializeTupleStruct = Compound<'s, 'o, PRETTY>;
    type SerializeTupleVariant = Compound<'s, 'o, PRETTY>;
    type SerializeMap = Compound<'s, 'o, PRETTY>;
    type SerializeStruct = Compound<'s, 'o, PRETTY>;
    type SerializeStructVariant = Compound<'s, 'o, PRETTY>;

    fn serialize_bool(self, v: bool) -> Result<(), Error> {
        // Two calls of fixed length, each a few moves, not one of either.
        if v {
            self.out.extend_from_slice(b"true");
        } else {
            self.out.extend_from_slice(b"false");
        }
        Ok(())
    }

    fn serialize_i8(self, v: i8) -> Result<(), Error> {
        self.i64(v.into());
        Ok(())
    }

    fn serialize_i16(self, v: i16) -> Result<(), Error> {
        self.i64(v.into());
        Ok(())
    }

    fn serialize_i32(self, v: i32) -> Result<(), Error> {
        self.i64(v.into());
        Ok(())
    }

    fn serialize_i64(self, v: i64) -> Result<(), Error> {
        self.i64(v);
        Ok(())
    }

    fn serialize_i128(self, v: i128) -> Result<(), Error> {
        use std::io::Write;
        let _ = write!(self.out, "{v}");
        Ok(())
    }

    fn serialize_u8(self, v: u8) -> Result<(), Error> {
        write_u64_bytes(self.out, v.into());
        Ok(())
    }

    fn serialize_u16(self, v: u16) -> Result<(), Error> {
        write_u64_bytes(self.out, v.into());
        Ok(())
    }

    fn serialize_u32(self, v: u32) -> Result<(), Error> {
        write_u64_bytes(self.out, v.into());
        Ok(())
    }

    fn serialize_u64(self, v: u64) -> Result<(), Error> {
        write_u64_bytes(self.out, v);
        Ok(())
    }

    fn serialize_u128(self, v: u128) -> Result<(), Error> {
        use std::io::Write;
        let _ = write!(self.out, "{v}");
        Ok(())
    }

    fn serialize_f32(self, v: f32) -> Result<(), Error> {
        if !v.is_finite() {
            return Err(unwritable(NOT_FINITE));
        }
        write_f32_bytes(self.out, v);
        Ok(())
    }

    fn serialize_f64(self, v: f64) -> Result<(), Error> {
        if !v.is_finite() {
            return Err(unwritable(NOT_FINITE));
        }
        write_f64_bytes(self.out, v);
        Ok(())
    }

    fn serialize_char(self, v: char) -> Result<(), Error> {
        write_str_bytes(self.out, v.encode_utf8(&mut [0; 4]));
        Ok(())
    }

    fn serialize_str(self, v: &str) -> Result<(), Error> {
        write_str_bytes(self.out, v);
        Ok(())
    }

    /// Bytes as an array of numbers, as serde_json writes them.
    fn serialize_bytes(self, v: &[u8]) -> Result<(), Error> {
        use ser::SerializeSeq;
        let mut seq = self.serialize_seq(Some(v.len()))?;
        for b in v {
            seq.serialize_element(b)?;
        }
        seq.end()
    }

    fn serialize_none(self) -> Result<(), Error> {
        self.out.extend_from_slice(b"null");
        Ok(())
    }

    fn serialize_some<T: ?Sized + Serialize>(self, value: &T) -> Result<(), Error> {
        value.serialize(self)
    }

    fn serialize_unit(self) -> Result<(), Error> {
        self.out.extend_from_slice(b"null");
        Ok(())
    }

    fn serialize_unit_struct(self, _name: &'static str) -> Result<(), Error> {
        self.out.extend_from_slice(b"null");
        Ok(())
    }

    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
    ) -> Result<(), Error> {
        write_str_bytes(self.out, variant);
        Ok(())
    }

    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        name: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        if name == NUMBER_TOKEN {
            return value.serialize(RawNumber(self.out));
        }
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        let mut c = self.open(b'{', false);
        c.key(variant);
        value.serialize(&mut *c.ser)?;
        c.close(b'}');
        Ok(())
    }

    fn serialize_seq(self, len: Option<usize>) -> Result<Compound<'s, 'o, PRETTY>, Error> {
        Ok(self.open(b'[', len == Some(0)))
    }

    fn serialize_tuple(self, len: usize) -> Result<Compound<'s, 'o, PRETTY>, Error> {
        Ok(self.open(b'[', len == 0))
    }

    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        len: usize,
    ) -> Result<Compound<'s, 'o, PRETTY>, Error> {
        Ok(self.open(b'[', len == 0))
    }

    /// `{"Variant":[...]}`; the array is closed by `end`.
    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Compound<'s, 'o, PRETTY>, Error> {
        let mut outer = self.open(b'{', false);
        outer.key(variant);
        let ser = outer.ser;
        Ok(ser.open(b'[', len == 0))
    }

    fn serialize_map(self, len: Option<usize>) -> Result<Compound<'s, 'o, PRETTY>, Error> {
        Ok(self.open(b'{', len == Some(0)))
    }

    fn serialize_struct(
        self,
        _name: &'static str,
        len: usize,
    ) -> Result<Compound<'s, 'o, PRETTY>, Error> {
        Ok(self.open(b'{', len == 0))
    }

    /// `{"Variant":{...}}`; the inner object is closed by `end`.
    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Compound<'s, 'o, PRETTY>, Error> {
        let mut outer = self.open(b'{', false);
        outer.key(variant);
        let ser = outer.ser;
        Ok(ser.open(b'{', len == 0))
    }

    fn collect_str<T: ?Sized + std::fmt::Display>(self, value: &T) -> Result<(), Error> {
        collect_str(self.out, value);
        Ok(())
    }
}

/// Writes `value`'s text as a JSON string, escaped as it is formatted,
/// with no `String` in between.
fn collect_str<T: ?Sized + std::fmt::Display>(out: &mut Vec<u8>, value: &T) {
    struct Escaped<'o>(&'o mut Vec<u8>);
    impl std::fmt::Write for Escaped<'_> {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            write_escaped_bytes(self.0, s.as_bytes());
            Ok(())
        }
    }
    use std::fmt::Write;
    out.push(b'"');
    let _ = write!(Escaped(out), "{value}");
    out.push(b'"');
}

const NOT_FINITE: &str = "a float is NaN or infinite, which JSON has no number for";

impl<const PRETTY: bool> ser::SerializeSeq for Compound<'_, '_, PRETTY> {
    type Ok = ();
    type Error = Error;

    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
        self.next();
        value.serialize(&mut *self.ser)
    }

    fn end(self) -> Result<(), Error> {
        self.close(b']');
        Ok(())
    }
}

impl<const PRETTY: bool> ser::SerializeTuple for Compound<'_, '_, PRETTY> {
    type Ok = ();
    type Error = Error;

    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
        ser::SerializeSeq::serialize_element(self, value)
    }

    fn end(self) -> Result<(), Error> {
        ser::SerializeSeq::end(self)
    }
}

impl<const PRETTY: bool> ser::SerializeTupleStruct for Compound<'_, '_, PRETTY> {
    type Ok = ();
    type Error = Error;

    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
        ser::SerializeSeq::serialize_element(self, value)
    }

    fn end(self) -> Result<(), Error> {
        ser::SerializeSeq::end(self)
    }
}

impl<const PRETTY: bool> ser::SerializeTupleVariant for Compound<'_, '_, PRETTY> {
    type Ok = ();
    type Error = Error;

    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
        ser::SerializeSeq::serialize_element(self, value)
    }

    /// Closes the array, then the object around it.
    fn end(self) -> Result<(), Error> {
        let Compound { ser, first, empty } = self;
        Compound {
            ser: &mut *ser,
            first,
            empty,
        }
        .close(b']');
        close_outer(ser);
        Ok(())
    }
}

/// Closes the one-key object around a variant's array or object.
fn close_outer<const PRETTY: bool>(ser: &mut Ser<'_, PRETTY>) {
    if PRETTY {
        ser.depth -= 1;
    }
    if PRETTY {
        ser.indent();
    }
    ser.out.push(b'}');
}

impl<const PRETTY: bool> ser::SerializeMap for Compound<'_, '_, PRETTY> {
    type Ok = ();
    type Error = Error;

    fn serialize_key<T: ?Sized + Serialize>(&mut self, key: &T) -> Result<(), Error> {
        self.next();
        key.serialize(MapKey(self.ser.out))?;
        self.colon();
        Ok(())
    }

    fn serialize_value<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
        value.serialize(&mut *self.ser)
    }

    fn end(self) -> Result<(), Error> {
        self.close(b'}');
        Ok(())
    }
}

impl<const PRETTY: bool> ser::SerializeStruct for Compound<'_, '_, PRETTY> {
    type Ok = ();
    type Error = Error;

    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        self.key(key);
        value.serialize(&mut *self.ser)
    }

    fn end(self) -> Result<(), Error> {
        self.close(b'}');
        Ok(())
    }
}

impl<const PRETTY: bool> ser::SerializeStructVariant for Compound<'_, '_, PRETTY> {
    type Ok = ();
    type Error = Error;

    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        ser::SerializeStruct::serialize_field(self, key, value)
    }

    /// Closes the object, then the one around it.
    fn end(self) -> Result<(), Error> {
        let Compound { ser, first, empty } = self;
        Compound {
            ser: &mut *ser,
            first,
            empty,
        }
        .close(b'}');
        close_outer(ser);
        Ok(())
    }
}

/// Serializers that take one kind of value and refuse the rest.
macro_rules! refuse {
    ($err:expr; $($method:ident($($arg:ty),*)),* $(,)?) => {$(
        fn $method(self, $(_: $arg),*) -> Result<(), Error> {
            Err($err)
        }
    )*};
}

macro_rules! refuse_compound {
    ($err:expr) => {
        fn serialize_some<T: ?Sized + Serialize>(self, _: &T) -> Result<(), Error> {
            Err($err)
        }
        fn serialize_newtype_variant<T: ?Sized + Serialize>(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
            _: &T,
        ) -> Result<(), Error> {
            Err($err)
        }
        fn serialize_seq(self, _: Option<usize>) -> Result<Impossible<(), Error>, Error> {
            Err($err)
        }
        fn serialize_tuple(self, _: usize) -> Result<Impossible<(), Error>, Error> {
            Err($err)
        }
        fn serialize_tuple_struct(
            self,
            _: &'static str,
            _: usize,
        ) -> Result<Impossible<(), Error>, Error> {
            Err($err)
        }
        fn serialize_tuple_variant(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
            _: usize,
        ) -> Result<Impossible<(), Error>, Error> {
            Err($err)
        }
        fn serialize_map(self, _: Option<usize>) -> Result<Impossible<(), Error>, Error> {
            Err($err)
        }
        fn serialize_struct(
            self,
            _: &'static str,
            _: usize,
        ) -> Result<Impossible<(), Error>, Error> {
            Err($err)
        }
        fn serialize_struct_variant(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
            _: usize,
        ) -> Result<Impossible<(), Error>, Error> {
            Err($err)
        }
    };
}

/// Writes a map key: a string as it is, a number, `bool` or `char` as a
/// string of its text, as serde_json does; anything else is refused.
struct MapKey<'o>(&'o mut Vec<u8>);

const BAD_KEY: &str =
    "a map key is not a string, a number, a bool or a char; JSON keys are strings";

macro_rules! key_as_text {
    ($($method:ident($t:ty)),*) => {$(
        fn $method(self, v: $t) -> Result<(), Error> {
            use std::io::Write;
            self.0.push(b'"');
            let _ = write!(self.0, "{v}");
            self.0.push(b'"');
            Ok(())
        }
    )*};
}

impl ser::Serializer for MapKey<'_> {
    type Ok = ();
    type Error = Error;
    type SerializeSeq = Impossible<(), Error>;
    type SerializeTuple = Impossible<(), Error>;
    type SerializeTupleStruct = Impossible<(), Error>;
    type SerializeTupleVariant = Impossible<(), Error>;
    type SerializeMap = Impossible<(), Error>;
    type SerializeStruct = Impossible<(), Error>;
    type SerializeStructVariant = Impossible<(), Error>;

    fn serialize_str(self, v: &str) -> Result<(), Error> {
        write_str_bytes(self.0, v);
        Ok(())
    }

    fn serialize_char(self, v: char) -> Result<(), Error> {
        write_str_bytes(self.0, v.encode_utf8(&mut [0; 4]));
        Ok(())
    }

    key_as_text!(
        serialize_bool(bool),
        serialize_i8(i8),
        serialize_i16(i16),
        serialize_i32(i32),
        serialize_i64(i64),
        serialize_i128(i128),
        serialize_u8(u8),
        serialize_u16(u16),
        serialize_u32(u32),
        serialize_u64(u64),
        serialize_u128(u128)
    );

    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
    ) -> Result<(), Error> {
        self.serialize_str(variant)
    }

    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        value.serialize(self)
    }

    fn collect_str<T: ?Sized + std::fmt::Display>(self, value: &T) -> Result<(), Error> {
        collect_str(self.0, value);
        Ok(())
    }

    refuse!(unwritable(BAD_KEY);
        serialize_f32(f32),
        serialize_f64(f64),
        serialize_bytes(&[u8]),
        serialize_none(),
        serialize_unit(),
        serialize_unit_struct(&'static str),
    );
    refuse_compound!(unwritable(BAD_KEY));
}

/// Writes the text of a [`Number`](crate::Number) kept as text, which
/// arrives as a string.
struct RawNumber<'o>(&'o mut Vec<u8>);

impl ser::Serializer for RawNumber<'_> {
    type Ok = ();
    type Error = Error;
    type SerializeSeq = Impossible<(), Error>;
    type SerializeTuple = Impossible<(), Error>;
    type SerializeTupleStruct = Impossible<(), Error>;
    type SerializeTupleVariant = Impossible<(), Error>;
    type SerializeMap = Impossible<(), Error>;
    type SerializeStruct = Impossible<(), Error>;
    type SerializeStructVariant = Impossible<(), Error>;

    fn serialize_str(self, v: &str) -> Result<(), Error> {
        // Only the text of a valid JSON number is sent under the token.
        self.0.extend_from_slice(v.as_bytes());
        Ok(())
    }

    refuse!(unwritable(RAW);
        serialize_bool(bool),
        serialize_i8(i8),
        serialize_i16(i16),
        serialize_i32(i32),
        serialize_i64(i64),
        serialize_u8(u8),
        serialize_u16(u16),
        serialize_u32(u32),
        serialize_u64(u64),
        serialize_f32(f32),
        serialize_f64(f64),
        serialize_char(char),
        serialize_bytes(&[u8]),
        serialize_none(),
        serialize_unit(),
        serialize_unit_struct(&'static str),
        serialize_unit_variant(&'static str, u32, &'static str),
    );
    refuse_compound!(unwritable(RAW));

    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        _: &T,
    ) -> Result<(), Error> {
        Err(unwritable(RAW))
    }
}

const RAW: &str = "a value other than a number's text was sent as a giong_json::Number";
