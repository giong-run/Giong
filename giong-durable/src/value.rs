//! What a step returns, as bytes in the journal.

use crate::error::{Code, Error};

/// A value a step can return: it is written to the journal when the step
/// first runs, and read back instead of running the step on replay.
pub trait Value: Sized {
    /// Appends the value's bytes to `out`.
    fn encode(&self, out: &mut Vec<u8>);
    /// Reads a value from the bytes `encode` wrote.
    fn decode(bytes: &[u8]) -> Result<Self, Error>;
}

fn bad(what: &str, len: usize) -> Error {
    Error::new(
        Code::DurableDecode,
        format!("a recorded value of {len} bytes is not a {what}"),
        "the step's return type changed since the workflow was recorded; keep the old type \
         for workflows already in flight, or give the changed step a new name.",
    )
}

impl Value for () {
    fn encode(&self, _: &mut Vec<u8>) {}
    fn decode(b: &[u8]) -> Result<Self, Error> {
        b.is_empty().then_some(()).ok_or_else(|| bad("()", b.len()))
    }
}

macro_rules! int {
    ($($t:ty),*) => {$(
        impl Value for $t {
            fn encode(&self, out: &mut Vec<u8>) {
                out.extend_from_slice(&self.to_le_bytes());
            }
            fn decode(b: &[u8]) -> Result<Self, Error> {
                b.try_into()
                    .map(<$t>::from_le_bytes)
                    .map_err(|_| bad(stringify!($t), b.len()))
            }
        }
    )*};
}
int!(u8, u16, u32, u64, i32, i64);

impl Value for bool {
    fn encode(&self, out: &mut Vec<u8>) {
        out.push(*self as u8);
    }
    fn decode(b: &[u8]) -> Result<Self, Error> {
        match b {
            [0] => Ok(false),
            [1] => Ok(true),
            _ => Err(bad("bool", b.len())),
        }
    }
}

impl Value for Vec<u8> {
    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(self);
    }
    fn decode(b: &[u8]) -> Result<Self, Error> {
        Ok(b.to_vec())
    }
}

impl Value for String {
    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(self.as_bytes());
    }
    fn decode(b: &[u8]) -> Result<Self, Error> {
        String::from_utf8(b.to_vec()).map_err(|_| bad("UTF-8 string", b.len()))
    }
}
