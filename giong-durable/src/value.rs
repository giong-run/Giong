//! What a step returns, as bytes in the journal.
//!
//! A value's first byte says its type, so that one that was recorded as
//! another type is an error and never read as something it was not. The
//! numbers of the types are in journals: they stay as they are.

use crate::error::{Code, Error};

/// A value a journal can keep: a workflow's input and output, what its steps
/// return, and messages. It is written when the step first runs, and read
/// back instead of running the step on replay.
///
/// Integers, `f64`, `bool`, `String`, `Vec<u8>`, `()`, and options and tuples
/// (of two to four) of values are values; with the `json` feature, `Json<T>`
/// is one for any type serde can write and read. Other crates cannot
/// implement it.
///
/// The type is recorded with the value. Reading a value as another type is
/// `GIONG-E0702`.
pub trait Value: sealed::Value {}

impl<T: sealed::Value> Value for T {}

pub(crate) mod sealed {
    use crate::Error;

    /// How a [`Value`](super::Value) is written. Its form may change as long
    /// as what older journals hold is read.
    pub trait Value: Sized {
        /// Appends the value's type and bytes to `out`.
        #[doc(hidden)]
        fn encode(&self, out: &mut Vec<u8>) -> Result<(), Error>;
        /// Reads a value from the bytes `encode` wrote.
        #[doc(hidden)]
        fn decode(bytes: &[u8]) -> Result<Self, Error>;
    }
}

use sealed::Value as Encoding;

const UNIT: u8 = 0;
const BOOL: u8 = 1;
const U8: u8 = 2;
const U16: u8 = 3;
const U32: u8 = 4;
const U64: u8 = 5;
const I32: u8 = 6;
const I64: u8 = 7;
const F64: u8 = 8;
const STRING: u8 = 9;
const BYTES: u8 = 10;
const NONE: u8 = 11;
const SOME: u8 = 12;
/// Tuples of two, three and four.
const TUPLE: [u8; 5] = [0, 0, 13, 14, 15];
#[cfg(feature = "json")]
const JSON: u8 = 16;
#[cfg(feature = "http")]
pub(crate) const HTTP: u8 = 17;

/// What a recorded value is, in words.
fn what(recorded: &[u8]) -> &'static str {
    match recorded {
        [UNIT, ..] => "a ()",
        [BOOL, ..] => "a bool",
        [U8, ..] => "a u8",
        [U16, ..] => "a u16",
        [U32, ..] => "a u32",
        [U64, ..] => "a u64",
        [I32, ..] => "an i32",
        [I64, ..] => "an i64",
        [F64, ..] => "an f64",
        [STRING, ..] => "a String",
        [BYTES, ..] => "a Vec<u8>",
        [NONE | SOME, ..] => "an Option",
        [13..=15, ..] => "a tuple",
        [16, ..] => "a Json",
        [17, ..] => "an HttpResponse",
        _ => "something this version of giong-durable does not know",
    }
}

/// `recorded` is not the `asked` that the code asks for. Whoever reads it
/// says whose it is ([`Error::of`]).
fn bad(asked: &str, recorded: &[u8]) -> Error {
    Error::new(
        Code::DurableDecode,
        format!(
            "{} of {} bytes, where the code asks for {asked}",
            what(recorded),
            recorded.len().saturating_sub(1),
        ),
        "the type changed since the value was recorded, or whoever sent the message uses \
         another one. Keep the old type for the workflows under way: a step of another type \
         is a new step, with a new name, behind Run::version.",
    )
}

fn too_big(len: usize) -> Error {
    Error::new(
        Code::DurableDecode,
        format!("a value of {len} bytes is too large for the journal"),
        "record a reference to the data (a file, an object's key) instead of the data.",
    )
}

/// `value`'s bytes, for the journal.
pub(crate) fn encoded<T: Value>(value: &T) -> Result<Vec<u8>, Error> {
    // Room for the type and a number, which are written apart.
    let mut out = Vec::with_capacity(16);
    value.encode(&mut out)?;
    if out.len() > MAX_VALUE {
        return Err(too_big(out.len()));
    }
    Ok(out)
}

/// The most bytes one value has in a journal: 256 MiB. PostgreSQL refuses a
/// message over 1 GiB, and one worker turn's records share one.
pub(crate) const MAX_VALUE: usize = 256 << 20;

/// The bytes of the recorded value after its type, if that is `tag`.
fn after(tag: u8, recorded: &[u8]) -> Option<&[u8]> {
    recorded
        .split_first()
        .filter(|(t, _)| **t == tag)
        .map(|(_, rest)| rest)
}

impl Encoding for () {
    fn encode(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        out.push(UNIT);
        Ok(())
    }
    fn decode(b: &[u8]) -> Result<Self, Error> {
        match b {
            [UNIT] => Ok(()),
            _ => Err(bad("()", b)),
        }
    }
}

macro_rules! numbers {
    ($($t:ident $tag:ident),*) => {$(
        impl Encoding for $t {
            fn encode(&self, out: &mut Vec<u8>) -> Result<(), Error> {
                out.push($tag);
                out.extend_from_slice(&self.to_le_bytes());
                Ok(())
            }
            fn decode(b: &[u8]) -> Result<Self, Error> {
                after($tag, b)
                    .and_then(|n| n.try_into().ok())
                    .map(<$t>::from_le_bytes)
                    .ok_or_else(|| bad(stringify!($t), b))
            }
        }
    )*};
}
numbers!(u8 U8, u16 U16, u32 U32, u64 U64, i32 I32, i64 I64, f64 F64);

impl Encoding for bool {
    fn encode(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        out.extend([BOOL, u8::from(*self)]);
        Ok(())
    }
    fn decode(b: &[u8]) -> Result<Self, Error> {
        match b {
            [BOOL, 0] => Ok(false),
            [BOOL, 1] => Ok(true),
            _ => Err(bad("bool", b)),
        }
    }
}

impl Encoding for Vec<u8> {
    fn encode(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        out.reserve_exact(1 + self.len());
        out.push(BYTES);
        out.extend_from_slice(self);
        Ok(())
    }
    fn decode(b: &[u8]) -> Result<Self, Error> {
        let bytes = after(BYTES, b).ok_or_else(|| bad("Vec<u8>", b))?;
        Ok(bytes.to_vec())
    }
}

impl Encoding for String {
    fn encode(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        out.reserve_exact(1 + self.len());
        out.push(STRING);
        out.extend_from_slice(self.as_bytes());
        Ok(())
    }
    fn decode(b: &[u8]) -> Result<Self, Error> {
        after(STRING, b)
            .and_then(|s| String::from_utf8(s.to_vec()).ok())
            .ok_or_else(|| bad("String", b))
    }
}

/// The type says whether there is a value, which follows.
impl<T: Encoding> Encoding for Option<T> {
    fn encode(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        match self {
            Some(v) => {
                out.push(SOME);
                v.encode(out)
            }
            None => {
                out.push(NONE);
                Ok(())
            }
        }
    }
    fn decode(b: &[u8]) -> Result<Self, Error> {
        match b {
            [NONE] => Ok(None),
            [SOME, value @ ..] => T::decode(value).map(Some),
            _ => Err(bad("Option", b)),
        }
    }
}

/// Each element but the last is preceded by its length (four bytes).
macro_rules! tuple {
    ($n:literal: $($first:ident . $i:tt),+ ; $last:ident . $l:tt) => {
        impl<$($first: Encoding,)+ $last: Encoding> Encoding for ($($first,)+ $last,) {
            fn encode(&self, out: &mut Vec<u8>) -> Result<(), Error> {
                out.push(TUPLE[$n]);
                $(
                    let at = out.len();
                    out.extend_from_slice(&[0; 4]);
                    self.$i.encode(out)?;
                    let len = u32::try_from(out.len() - at - 4)
                        .map_err(|_| too_big(out.len()))?;
                    out[at..at + 4].copy_from_slice(&len.to_le_bytes());
                )+
                self.$l.encode(out)
            }
            fn decode(b: &[u8]) -> Result<Self, Error> {
                let asked = || bad(concat!("a tuple of ", $n), b);
                let mut rest = after(TUPLE[$n], b).ok_or_else(asked)?;
                Ok((
                    $({
                        let (len, tail) = rest.split_first_chunk::<4>().ok_or_else(asked)?;
                        let (value, tail) = tail
                            .split_at_checked(u32::from_le_bytes(*len) as usize)
                            .ok_or_else(asked)?;
                        rest = tail;
                        $first::decode(value)?
                    },)+
                    $last::decode(rest)?,
                ))
            }
        }
    };
}
tuple!(2: A.0; B.1);
tuple!(3: A.0, B.1; C.2);
tuple!(4: A.0, B.1, C.2; D.3);

/// Any type serde can write and read, kept in the journal as JSON:
/// `run.step("quote", async |_| Ok(Json(quote().await?)))`.
///
/// What is read back must be what was written: a field serde skips has its
/// default on replay, and the workflow may then take another path.
///
/// Two inputs are the same if their JSON is, byte for byte. A `HashMap`
/// writes its entries in another order each time, a `BTreeMap` in one. And a
/// field that new code adds to an input needs more than `#[serde(default)]`:
/// leave it out while it has nothing to say
/// (`#[serde(default, skip_serializing_if = "Option::is_none")]`), so that a
/// request that is repeated after the deploy is still the same one.
#[cfg(feature = "json")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Json<T>(pub T);

#[cfg(feature = "json")]
impl<T> std::ops::Deref for Json<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

#[cfg(feature = "json")]
impl<T: serde::Serialize + serde::de::DeserializeOwned> Encoding for Json<T> {
    fn encode(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        out.push(JSON);
        giong_json::serde::write_to(out, &self.0).map_err(|e| {
            Error::new(
                Code::DurableDecode,
                format!("the value cannot be written as JSON: {e}"),
                "the journal keeps it as JSON: give maps string keys, and floats finite \
                 values.",
            )
        })
    }
    fn decode(b: &[u8]) -> Result<Self, Error> {
        let json = after(JSON, b).ok_or_else(|| bad("Json", b))?;
        giong_json::serde::from_slice(json).map(Json).map_err(|e| {
            Error::new(
                Code::DurableDecode,
                format!(
                    "a Json of {} bytes that does not read back: {e}",
                    json.len()
                ),
                "the type changed since the value was recorded: give new fields a default \
                 (#[serde(default)]), or keep the old type for the workflows under way, and \
                 make the new one a new step behind Run::version.",
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(v: &impl Value) -> Vec<u8> {
        encoded(v).unwrap()
    }

    /// Journals hold these: none may change.
    #[test]
    fn the_form_of_each_type_stays() {
        let bytes_of: [(Vec<u8>, &[u8]); 16] = [
            (bytes(&()), &[0]),
            (bytes(&true), &[1, 1]),
            (bytes(&7u8), &[2, 7]),
            (bytes(&0x0102u16), &[3, 2, 1]),
            (bytes(&1u32), &[4, 1, 0, 0, 0]),
            (bytes(&1u64), &[5, 1, 0, 0, 0, 0, 0, 0, 0]),
            (bytes(&-1i32), &[6, 255, 255, 255, 255]),
            (bytes(&-2i64), &[7, 254, 255, 255, 255, 255, 255, 255, 255]),
            (bytes(&1f64), &[8, 0, 0, 0, 0, 0, 0, 240, 63]),
            (bytes(&"é".to_owned()), &[9, 0xc3, 0xa9]),
            (bytes(&vec![1u8, 2]), &[10, 1, 2]),
            (bytes(&None::<u8>), &[11]),
            (bytes(&Some(3u8)), &[12, 2, 3]),
            (bytes(&(1u8, true)), &[13, 2, 0, 0, 0, 2, 1, 1, 1]),
            (bytes(&((), (), ())), &[14, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0]),
            (
                bytes(&((), (), (), ())),
                &[15, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0],
            ),
        ];
        for (is, should) in bytes_of {
            assert_eq!(is, should);
        }
        #[cfg(feature = "json")]
        assert_eq!(bytes(&Json(vec![1, 2])), b"\x10[1,2]");
    }

    /// One that takes as many bytes as it says, and nothing to make.
    struct Long(usize);

    impl Encoding for Long {
        fn encode(&self, out: &mut Vec<u8>) -> Result<(), Error> {
            *out = vec![0; self.0];
            Ok(())
        }
        fn decode(_: &[u8]) -> Result<Self, Error> {
            unreachable!("it is not recorded")
        }
    }

    #[test]
    fn a_value_that_no_journal_takes_is_refused() {
        assert_eq!(encoded(&Long(MAX_VALUE)).unwrap().len(), MAX_VALUE);
        let e = encoded(&Long(MAX_VALUE + 1)).unwrap_err();
        assert!(e.message().contains(&(MAX_VALUE + 1).to_string()), "{e}");
    }

    /// Whatever was recorded is read as its type and as no other.
    #[test]
    fn a_value_reads_as_its_own_type_only() {
        fn reads<T: Value>(b: &[u8]) -> bool {
            match T::decode(b) {
                Ok(v) => {
                    assert_eq!(bytes(&v), b);
                    true
                }
                Err(e) => {
                    assert_eq!(e.code(), Code::DurableDecode);
                    false
                }
            }
        }
        type Read = fn(&[u8]) -> bool;
        let all: Vec<(Vec<u8>, Read)> = vec![
            (bytes(&()), reads::<()>),
            (bytes(&false), reads::<bool>),
            (bytes(&1u8), reads::<u8>),
            (bytes(&1u16), reads::<u16>),
            (bytes(&1u32), reads::<u32>),
            (bytes(&1u64), reads::<u64>),
            (bytes(&1i32), reads::<i32>),
            (bytes(&1i64), reads::<i64>),
            (bytes(&1f64), reads::<f64>),
            (bytes(&"1".to_owned()), reads::<String>),
            (bytes(&vec![1u8]), reads::<Vec<u8>>),
            (bytes(&Some(1u8)), reads::<Option<u8>>),
            (bytes(&Some(1i32)), reads::<Option<i32>>),
            (bytes(&(1u8, 2u8)), reads::<(u8, u8)>),
            (bytes(&(1u8, 2u16)), reads::<(u8, u16)>),
            (bytes(&(1u8, 2u8, 3u8)), reads::<(u8, u8, u8)>),
            (bytes(&(1u8, 2u8, 3u8, 4u8)), reads::<(u8, u8, u8, u8)>),
            #[cfg(feature = "json")]
            (bytes(&Json(1u8)), reads::<Json<u8>>),
        ];
        for (i, (b, _)) in all.iter().enumerate() {
            for (j, (_, read)) in all.iter().enumerate() {
                assert_eq!(read(b), i == j, "{b:?} as type {j}");
                // Nor what was cut short or has more behind it, but for the
                // types that end where the bytes do.
                let open = matches!(b[0], STRING | BYTES);
                assert!(!read(&b[..b.len() - 1]) || open);
                assert!(!read(&[b, &[0][..]].concat()) || open);
            }
        }
        assert!(!reads::<String>(&[STRING, 0xff]));
        let e = u64::decode(&bytes(&"abc".to_owned())).unwrap_err();
        let says = "a String of 3 bytes, where the code asks for u64";
        assert_eq!(e.message(), says);
    }
}
