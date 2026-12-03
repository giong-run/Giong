//! Reading JSON text: strict RFC 8259, with limits.

use crate::map::SCAN;
use crate::number::N;
use crate::{Error, ErrorKind, Map, Number, Value};

/// The deepest nesting [`Options::max_depth`] accepts. Values are dropped,
/// compared and written recursively, so a deeper tree could overflow a
/// thread's stack after parsing.
pub const MAX_DEPTH: usize = 4096;

/// How to parse: the limits, and whether repeated keys are allowed.
///
/// The defaults are strict: nesting up to 128 levels, any length, and an
/// object that repeats a key is refused (I-JSON, RFC 7493), because parsers
/// disagree on which of the two values counts and that disagreement has
/// been used to slip values past checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    pub(crate) max_depth: usize,
    pub(crate) max_bytes: usize,
    pub(crate) allow_duplicate_keys: bool,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            max_depth: 128,
            max_bytes: usize::MAX,
            allow_duplicate_keys: false,
        }
    }
}

impl Options {
    /// The defaults: depth 128, no length limit, repeated keys refused.
    pub fn new() -> Options {
        Options::default()
    }

    /// The deepest nesting of arrays and objects accepted
    /// (`GIONG-E4305` past it); at most [`MAX_DEPTH`], larger values are
    /// taken as `MAX_DEPTH`.
    pub fn max_depth(mut self, depth: usize) -> Options {
        self.max_depth = depth.min(MAX_DEPTH);
        self
    }

    /// The longest text accepted, in bytes (`GIONG-E4307` past it).
    pub fn max_bytes(mut self, bytes: usize) -> Options {
        self.max_bytes = bytes;
        self
    }

    /// Accepts an object that repeats a key, keeping the key's first place
    /// and its last value, as most parsers do. Off by default.
    pub fn allow_duplicate_keys(mut self, allow: bool) -> Options {
        self.allow_duplicate_keys = allow;
        self
    }

    /// Parses `text`, which must hold exactly one JSON value.
    pub fn parse(&self, text: &str) -> Result<Value, Error> {
        Parser::new(text.as_bytes(), *self, Some(text)).document()
    }

    /// Parses bytes, which must be UTF-8 and hold exactly one JSON value.
    pub fn parse_bytes(&self, bytes: &[u8]) -> Result<Value, Error> {
        // Valid UTF-8 (nearly every body) is checked once, all at once, which
        // is faster than run by run; otherwise each string is checked as it
        // is read, so the error is the first one in the text.
        // Text over the length limit is refused before it is read at all.
        let text = (bytes.len() <= self.max_bytes)
            .then(|| std::str::from_utf8(bytes).ok())
            .flatten();
        Parser::new(bytes, *self, text).document()
    }
}

/// Parses `text` with the default [`Options`].
///
/// ```
/// let v = giong_json::parse(r#"{"id": 7, "tags": ["a", "b"]}"#)?;
/// assert_eq!(v["id"], 7);
/// assert_eq!(v["tags"][1], "b");
/// # Ok::<(), giong_json::Error>(())
/// ```
pub fn parse(text: &str) -> Result<Value, Error> {
    Options::default().parse(text)
}

/// Parses UTF-8 bytes, such as a request body, with the default
/// [`Options`].
pub fn parse_bytes(bytes: &[u8]) -> Result<Value, Error> {
    Options::default().parse_bytes(bytes)
}

/// The detail of a repeated key's error.
const REPEAT: &str = "this key is already in the object";

enum Frame {
    /// An array, whose items so far are in the shared item stack from this
    /// position on.
    Array(usize),
    /// An object, whose keys and values so far are in the shared field
    /// stack from this position on; the key whose value comes next, and
    /// where that key starts (for the error if it is a repeat).
    Object(usize, String, usize),
}

/// A number as read: an integer that fits 64 bits, or the text of any
/// other number.
pub(crate) enum Num<'a> {
    Pos(u64),
    Neg(i64),
    /// Read as an f64 in the same pass (`scan_number::<true>`).
    #[cfg_attr(not(feature = "serde"), allow(dead_code))]
    Float(f64),
    Text(&'a str),
}

pub(crate) struct Parser<'a> {
    pub(crate) input: &'a [u8],
    pub(crate) pos: usize,
    pub(crate) opts: Options,
    /// The input as `&str` when it is known to be UTF-8.
    text: Option<&'a str>,
}

impl<'a> Parser<'a> {
    pub(crate) fn new(input: &'a [u8], opts: Options, text: Option<&'a str>) -> Parser<'a> {
        Parser {
            input,
            pos: 0,
            opts,
            text,
        }
    }

    pub(crate) fn err(&self, kind: ErrorKind, detail: &'static str) -> Error {
        Error::at(kind, detail, self.input, self.pos)
    }

    pub(crate) fn err_at(&self, kind: ErrorKind, detail: &'static str, at: usize) -> Error {
        Error::at(kind, detail, self.input, at)
    }

    pub(crate) fn peek(&self) -> Option<u8> {
        self.input.get(self.pos).copied()
    }

    #[inline]
    pub(crate) fn skip_ws(&mut self) {
        let input = self.input;
        let mut pos = self.pos;
        while let Some(b' ' | b'\t' | b'\n' | b'\r') = input.get(pos) {
            pos += 1;
            // Indentation: eight spaces at a time.
            while let Some(chunk) = input.get(pos..pos + 8) {
                if chunk != b"        " {
                    break;
                }
                pos += 8;
            }
        }
        self.pos = pos;
    }

    fn document(mut self) -> Result<Value, Error> {
        if self.input.len() > self.opts.max_bytes {
            let at = self.opts.max_bytes;
            return Err(self.err_at(ErrorKind::TooLarge, "the text is longer than the limit", at));
        }
        let mut stack: Vec<Frame> = Vec::new();
        // The items of every open array, innermost last: an array is moved
        // out in one allocation of its exact length when it closes, instead
        // of growing its own vector item by item.
        let mut items: Vec<Value> = Vec::new();
        // The same for objects, with where each key starts.
        let mut fields: Vec<(String, Value)> = Vec::new();
        let mut field_ats: Vec<usize> = Vec::new();
        'value: loop {
            self.skip_ws();
            let mut v = match self.peek() {
                Some(b'{') => {
                    self.deeper(stack.len())?;
                    self.pos += 1;
                    self.skip_ws();
                    if self.peek() == Some(b'}') {
                        self.pos += 1;
                        Value::Object(Map::new())
                    } else {
                        let (key, at) = self.key()?;
                        stack.push(Frame::Object(fields.len(), key, at));
                        continue 'value;
                    }
                }
                Some(b'[') => {
                    self.deeper(stack.len())?;
                    self.pos += 1;
                    self.skip_ws();
                    if self.peek() == Some(b']') {
                        self.pos += 1;
                        Value::Array(Vec::new())
                    } else {
                        stack.push(Frame::Array(items.len()));
                        continue 'value;
                    }
                }
                Some(b'"') => Value::String(self.string()?),
                Some(b't') => self.word(b"true", Value::Bool(true))?,
                Some(b'f') => self.word(b"false", Value::Bool(false))?,
                Some(b'n') => self.word(b"null", Value::Null)?,
                Some(b'-' | b'0'..=b'9') => Value::Number(self.number()?),
                _ => return Err(self.not_a_value(stack.is_empty())),
            };
            // `v` is complete: give it to the array or object it is in,
            // closing those that end with it.
            loop {
                match stack.last_mut() {
                    None => {
                        self.end()?;
                        return Ok(v);
                    }
                    Some(&mut Frame::Array(start)) => {
                        items.push(v);
                        self.skip_ws();
                        match self.peek() {
                            Some(b',') => {
                                self.pos += 1;
                                continue 'value;
                            }
                            Some(b']') => {
                                self.pos += 1;
                                stack.pop();
                                v = Value::Array(items.split_off(start));
                            }
                            None => {
                                return Err(
                                    self.err(ErrorKind::Truncated, "an array is not closed")
                                );
                            }
                            Some(_) => {
                                return Err(self.err(
                                    ErrorKind::Syntax,
                                    "expected `,` or `]` after an array item",
                                ));
                            }
                        }
                    }
                    Some(Frame::Object(start, key, at)) => {
                        let (start, key, at) = (*start, std::mem::take(key), *at);
                        // The first keys are checked for repeats here, the
                        // rest when the object closes and its index is
                        // built.
                        let tail = &mut fields[start..];
                        let repeat = if tail.len() < SCAN {
                            tail.iter().position(|(k, _)| *k == key)
                        } else {
                            None
                        };
                        match repeat {
                            None => {
                                fields.push((key, v));
                                field_ats.push(at);
                            }
                            Some(i) if self.opts.allow_duplicate_keys => tail[i].1 = v,
                            Some(_) => {
                                return Err(self.err_at(ErrorKind::DuplicateKey, REPEAT, at));
                            }
                        }
                        self.skip_ws();
                        match self.peek() {
                            Some(b',') => {
                                self.pos += 1;
                                self.skip_ws();
                                let (next, next_at) = self.key()?;
                                let Some(Frame::Object(_, key, at)) = stack.last_mut() else {
                                    unreachable!("the top frame is an object")
                                };
                                *key = next;
                                *at = next_at;
                                continue 'value;
                            }
                            Some(b'}') => {
                                self.pos += 1;
                                let Some(Frame::Object(start, ..)) = stack.pop() else {
                                    unreachable!("the top frame is an object")
                                };
                                let entries = fields.split_off(start);
                                match Map::from_parsed(entries, self.opts.allow_duplicate_keys) {
                                    Ok(map) => v = Value::Object(map),
                                    Err(i) => {
                                        let at = field_ats[start + i];
                                        return Err(self.err_at(
                                            ErrorKind::DuplicateKey,
                                            REPEAT,
                                            at,
                                        ));
                                    }
                                }
                                field_ats.truncate(start);
                            }
                            None => {
                                return Err(
                                    self.err(ErrorKind::Truncated, "an object is not closed")
                                );
                            }
                            Some(_) => {
                                return Err(self.err(
                                    ErrorKind::Syntax,
                                    "expected `,` or `}` after an object's value",
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    /// The error for what is at `pos`, which does not start a value;
    /// `top`: the value is the document's, not an item or a member.
    #[cold]
    pub(crate) fn not_a_value(&self, top: bool) -> Error {
        match self.peek() {
            Some(b'+' | b'.') => self.err(ErrorKind::Number, "a number starts with `-` or a digit"),
            Some(b'N' | b'I') => {
                self.err(ErrorKind::Number, "NaN and Infinity are not JSON numbers")
            }
            Some(b']' | b'}') if self.after_comma() => {
                self.err(ErrorKind::Syntax, "a comma is followed by no item")
            }
            Some(b'\'') => self.err(ErrorKind::Syntax, "strings take double quotes, not single"),
            Some(b'/') => self.err(ErrorKind::Syntax, "JSON has no comments"),
            Some(_) => self.err(ErrorKind::Syntax, "expected a value"),
            None => self.err(
                ErrorKind::Truncated,
                if top && self.input.iter().all(u8::is_ascii_whitespace) {
                    "there is no value"
                } else {
                    "expected a value"
                },
            ),
        }
    }

    /// Checks that only white space follows the document's value.
    pub(crate) fn end(&mut self) -> Result<(), Error> {
        self.skip_ws();
        if self.pos != self.input.len() {
            if let Some(b"//" | b"/*") = self.input.get(self.pos..self.pos + 2) {
                return Err(self.err(ErrorKind::Syntax, "JSON has no comments"));
            }
            return Err(self.err(ErrorKind::TrailingData, "text follows the value"));
        }
        Ok(())
    }

    /// Whether the last byte before `pos` that is not white space is a
    /// comma.
    fn after_comma(&self) -> bool {
        self.input[..self.pos]
            .iter()
            .rev()
            .find(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
            == Some(&b',')
    }

    /// Checks that one more level of nesting is allowed.
    pub(crate) fn deeper(&self, depth: usize) -> Result<(), Error> {
        if depth >= self.opts.max_depth {
            return Err(self.err(
                ErrorKind::TooDeep,
                "arrays and objects nest deeper than the limit",
            ));
        }
        Ok(())
    }

    /// A key and its colon; the key's offset.
    fn key(&mut self) -> Result<(String, usize), Error> {
        let at = self.pos;
        self.key_start()?;
        let key = self.string()?;
        self.colon()?;
        Ok((key, at))
    }

    /// Checks that a key starts at `pos`.
    pub(crate) fn key_start(&self) -> Result<(), Error> {
        match self.peek() {
            Some(b'"') => Ok(()),
            Some(b'}') => Err(self.err(ErrorKind::Syntax, "a comma is followed by no key")),
            Some(b'\'') => Err(self.err(ErrorKind::Syntax, "keys take double quotes, not single")),
            None => Err(self.err(ErrorKind::Truncated, "an object is not closed")),
            Some(_) => Err(self.err(ErrorKind::Syntax, "expected a key in double quotes")),
        }
    }

    /// The colon after a key, and the white space around it.
    pub(crate) fn colon(&mut self) -> Result<(), Error> {
        self.skip_ws();
        match self.peek() {
            Some(b':') => self.pos += 1,
            None => return Err(self.err(ErrorKind::Truncated, "an object is not closed")),
            Some(_) => return Err(self.err(ErrorKind::Syntax, "expected `:` after a key")),
        }
        Ok(())
    }

    fn word(&mut self, word: &'static [u8], v: Value) -> Result<Value, Error> {
        self.literal(word)?;
        Ok(v)
    }

    /// `true`, `false` or `null`, whose first letter is at `pos`.
    pub(crate) fn literal(&mut self, word: &'static [u8]) -> Result<(), Error> {
        let rest = &self.input[self.pos..];
        if rest.starts_with(word) {
            self.pos += word.len();
            return Ok(());
        }
        if word.starts_with(rest) {
            self.pos = self.input.len();
            return Err(self.err(ErrorKind::Truncated, "the text ends inside a word"));
        }
        Err(self.err(
            ErrorKind::Syntax,
            "expected a value (true, false and null are lower case)",
        ))
    }

    fn digits(&mut self) -> usize {
        let start = self.pos;
        while let Some(b'0'..=b'9') = self.peek() {
            self.pos += 1;
        }
        self.pos - start
    }

    /// The digits after a number's `.`, as [`digits`](Self::digits), also
    /// adding them to `man` while it has room for 19 significant digits
    /// (each one lowering `exp10`); a nonzero digit past those sets
    /// `inexact`. Eight digits at a time while they fit.
    #[cfg(feature = "serde")]
    fn fraction(
        &mut self,
        man: &mut u64,
        taken: &mut u32,
        exp10: &mut i32,
        inexact: &mut bool,
    ) -> usize {
        let input = self.input;
        let start = self.pos;
        let mut pos = start;
        while *taken <= 11 {
            let Some(chunk) = input.get(pos..pos + 8) else {
                break;
            };
            let v = u64::from_le_bytes(chunk.try_into().expect("8 bytes"));
            // Every byte 0x30..=0x39.
            if (v & 0xf0f0_f0f0_f0f0_f0f0)
                | (((v.wrapping_add(0x0606_0606_0606_0606)) & 0xf0f0_f0f0_f0f0_f0f0) >> 4)
                != 0x3333_3333_3333_3333
            {
                break;
            }
            *man = *man * 100_000_000 + eight_digits(v);
            if *man != 0 {
                *taken += 8;
            }
            *exp10 -= 8;
            pos += 8;
        }
        while let Some(&d @ b'0'..=b'9') = input.get(pos) {
            if *taken < 19 {
                *man = *man * 10 + u64::from(d - b'0');
                *exp10 -= 1;
                if *man != 0 {
                    *taken += 1;
                }
            } else if d != b'0' {
                *inexact = true;
            }
            pos += 1;
        }
        self.pos = pos;
        pos - start
    }

    #[cfg(not(feature = "serde"))]
    fn fraction(&mut self, _: &mut u64, _: &mut u32, _: &mut i32, _: &mut bool) -> usize {
        self.digits()
    }

    fn number(&mut self) -> Result<Number, Error> {
        Ok(Number(match self.number_raw()? {
            Num::Pos(n) => N::Pos(n),
            Num::Neg(n) => N::Neg(n),
            Num::Float(f) => N::Float(f),
            Num::Text(t) => N::text(t),
        }))
    }

    /// A number, whose first character (`-` or a digit) is at `pos`.
    pub(crate) fn number_raw(&mut self) -> Result<Num<'a>, Error> {
        self.scan_number::<false>()
    }

    /// [`number_raw`](Self::number_raw), and with `FLOAT` a number that is
    /// not a 64-bit integer is read as an f64 in the same pass where it
    /// can be ([`Num::Float`]); otherwise, and always without `FLOAT`, it
    /// is kept as text.
    #[inline]
    pub(crate) fn scan_number<const FLOAT: bool>(&mut self) -> Result<Num<'a>, Error> {
        let start = self.pos;
        let neg = self.peek() == Some(b'-');
        if neg {
            self.pos += 1;
        }
        // The integer part.
        let mut magnitude: u64 = 0;
        let mut fits = true;
        let integer_start = self.pos;
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
                if let Some(b'0'..=b'9') = self.peek() {
                    return Err(self.err(ErrorKind::Number, "a number has a leading zero"));
                }
            }
            Some(b'1'..=b'9') => {
                while let Some(d @ b'0'..=b'9') = self.peek() {
                    let digit = u64::from(d - b'0');
                    match magnitude.checked_mul(10).and_then(|m| m.checked_add(digit)) {
                        Some(m) => magnitude = m,
                        None => fits = false,
                    }
                    self.pos += 1;
                }
            }
            None => return Err(self.err(ErrorKind::Truncated, "the text ends inside a number")),
            Some(_) => return Err(self.err(ErrorKind::Number, "expected a digit after `-`")),
        }
        // For FLOAT: the significant digits so far (up to 19) as an
        // integer, the power of ten that scales it, and whether a nonzero
        // digit was dropped.
        let mut taken = (self.pos - integer_start) as u32;
        let mut inexact = !fits || taken > 19;
        let mut man = magnitude;
        let mut exp10 = 0i32;
        if magnitude == 0 {
            taken = 0;
        }
        let mut integer = true;
        if self.peek() == Some(b'.') {
            integer = false;
            self.pos += 1;
            let count = if FLOAT && !inexact {
                self.fraction(&mut man, &mut taken, &mut exp10, &mut inexact)
            } else {
                self.digits()
            };
            if count == 0 {
                return Err(match self.peek() {
                    None => self.err(ErrorKind::Truncated, "the text ends inside a number"),
                    Some(_) => self.err(ErrorKind::Number, "expected a digit after `.`"),
                });
            }
        }
        if let Some(b'e' | b'E') = self.peek() {
            integer = false;
            self.pos += 1;
            let negative = self.peek() == Some(b'-');
            if let Some(b'+' | b'-') = self.peek() {
                self.pos += 1;
            }
            let start = self.pos;
            let mut e = 0i32;
            while let Some(d @ b'0'..=b'9') = self.peek() {
                // Far past any float's range is as good as further.
                e = (e * 10 + i32::from(d - b'0')).min(100_000);
                self.pos += 1;
            }
            if self.pos == start {
                return Err(match self.peek() {
                    None => self.err(ErrorKind::Truncated, "the text ends inside a number"),
                    Some(_) => self.err(ErrorKind::Number, "expected a digit in the exponent"),
                });
            }
            exp10 += if negative { -e } else { e };
        }
        if integer && fits {
            if !neg {
                return Ok(Num::Pos(magnitude));
            }
            if magnitude != 0 && magnitude <= 1 << 63 {
                return Ok(Num::Neg((magnitude as i64).wrapping_neg()));
            }
        }
        #[cfg(not(feature = "serde"))]
        let _ = (man, exp10, inexact);
        #[cfg(feature = "serde")]
        if FLOAT && !inexact {
            if let Some(f) = crate::read_float::decimal_to_f64(man, exp10) {
                return Ok(Num::Float(if neg { -f } else { f }));
            }
        }
        // Everything else (fractions, exponents, -0, integers past 64 bits)
        // is kept as written; it is ASCII.
        let text = &self.input[start..self.pos];
        Ok(Num::Text(std::str::from_utf8(text).expect("ASCII")))
    }

    /// A string; `pos` is at its opening quote.
    fn string(&mut self) -> Result<String, Error> {
        let mut out = String::new();
        Ok(match self.string_parts(&mut out)? {
            Some(s) => s.to_owned(),
            None => out,
        })
    }

    /// A string; `pos` is at its opening quote. A string with no escapes
    /// is given as a slice of the input; one with escapes is decoded
    /// into `out` (cleared first), and `None` is given.
    pub(crate) fn string_parts(&mut self, out: &mut String) -> Result<Option<&'a str>, Error> {
        self.pos += 1;
        let mut start = self.pos;
        let mut escaped = false;
        loop {
            self.scan();
            let run = &self.input[start..self.pos];
            match self.peek() {
                Some(b'"') => {
                    let s = self.text(run, start)?;
                    self.pos += 1;
                    if !escaped {
                        return Ok(Some(s));
                    }
                    out.push_str(s);
                    return Ok(None);
                }
                Some(b'\\') => {
                    let s = self.text(run, start)?;
                    if !escaped {
                        escaped = true;
                        out.clear();
                        out.reserve(run.len() + 16);
                    }
                    out.push_str(s);
                    out.push(self.escape()?);
                    // Escapes often come in runs (\u3042\u3044): the next
                    // one directly, without looking for the end of a run.
                    while self.peek() == Some(b'\\') {
                        out.push(self.escape()?);
                    }
                    start = self.pos;
                }
                Some(b) => {
                    debug_assert!(b < 0x20);
                    return Err(self.err(
                        ErrorKind::String,
                        "a control character in a string must be escaped (\\n, \\t, \\u0001)",
                    ));
                }
                None => {
                    return Err(self.err(ErrorKind::Truncated, "a string is not closed"));
                }
            }
        }
    }

    /// Moves `pos` to the next `"`, `\` or control character, or the end.
    fn scan(&mut self) {
        self.pos = crate::write::next_special(self.input, self.pos);
    }

    /// Bytes of a string between escapes, checked as UTF-8 unless the
    /// input is known to be UTF-8. A run starts and ends next to ASCII (a
    /// quote, an escape or a control character), so it is on character
    /// boundaries.
    fn text(&self, run: &'a [u8], start: usize) -> Result<&'a str, Error> {
        if let Some(s) = self.text.and_then(|t| t.get(start..start + run.len())) {
            return Ok(s);
        }
        match std::str::from_utf8(run) {
            Ok(s) => Ok(s),
            Err(e) => {
                debug_assert!(self.text.is_none());
                Err(self.err_at(
                    ErrorKind::String,
                    "a string holds bytes that are not UTF-8",
                    start + e.valid_up_to(),
                ))
            }
        }
    }

    /// An escape; `pos` is at its backslash.
    fn escape(&mut self) -> Result<char, Error> {
        let at = self.pos;
        self.pos += 1;
        let c = match self.peek() {
            Some(b'"') => '"',
            Some(b'\\') => '\\',
            Some(b'/') => '/',
            Some(b'b') => '\u{8}',
            Some(b'f') => '\u{c}',
            Some(b'n') => '\n',
            Some(b'r') => '\r',
            Some(b't') => '\t',
            Some(b'u') => {
                self.pos += 1;
                let hi = self.hex4()?;
                return match hi {
                    0xd800..=0xdbff => {
                        if self.input.get(self.pos..self.pos + 2) != Some(b"\\u") {
                            let rest = &self.input[self.pos..];
                            if rest.len() < 2 && b"\\u".starts_with(rest) {
                                return Err(
                                    self.err(ErrorKind::Truncated, "a string is not closed")
                                );
                            }
                            return Err(self.err_at(
                                ErrorKind::String,
                                "a UTF-16 high surrogate escape is not followed by a low one",
                                at,
                            ));
                        }
                        self.pos += 2;
                        let lo = self.hex4()?;
                        if !(0xdc00..=0xdfff).contains(&lo) {
                            return Err(self.err_at(
                                ErrorKind::String,
                                "a UTF-16 high surrogate escape is not followed by a low one",
                                at,
                            ));
                        }
                        let c = 0x10000 + ((hi - 0xd800) << 10) + (lo - 0xdc00);
                        Ok(char::from_u32(c).expect("a surrogate pair is a char"))
                    }
                    0xdc00..=0xdfff => Err(self.err_at(
                        ErrorKind::String,
                        "a UTF-16 low surrogate escape has no high one before it",
                        at,
                    )),
                    c => Ok(char::from_u32(c).expect("not a surrogate")),
                };
            }
            None => return Err(self.err(ErrorKind::Truncated, "a string is not closed")),
            Some(_) => {
                return Err(self.err_at(
                    ErrorKind::String,
                    "an unknown escape (JSON has \\\" \\\\ \\/ \\b \\f \\n \\r \\t \\uXXXX)",
                    at,
                ));
            }
        };
        self.pos += 1;
        Ok(c)
    }

    fn hex4(&mut self) -> Result<u32, Error> {
        // Four digits by table; anything else goes the slow way, which
        // names the error.
        if let Some(&[a, b, c, d]) = self.input.get(self.pos..self.pos + 4) {
            let v = [a, b, c, d].map(|x| HEX[usize::from(x)]);
            if v.iter().all(|&x| x >= 0) {
                self.pos += 4;
                return Ok(v.iter().fold(0, |n, &x| n << 4 | x as u32));
            }
        }
        let mut n = 0;
        for _ in 0..4 {
            let d = match self.peek() {
                Some(b @ b'0'..=b'9') => b - b'0',
                Some(b @ b'a'..=b'f') => b - b'a' + 10,
                Some(b @ b'A'..=b'F') => b - b'A' + 10,
                None => return Err(self.err(ErrorKind::Truncated, "a string is not closed")),
                Some(_) => {
                    return Err(self.err(ErrorKind::String, "\\u takes four hexadecimal digits"));
                }
            };
            n = n * 16 + u32::from(d);
            self.pos += 1;
        }
        Ok(n)
    }
}

/// Each byte's value as a hexadecimal digit, or -1.
const HEX: [i8; 256] = {
    let mut table = [-1i8; 256];
    let mut i = 0;
    while i < 10 {
        table[b'0' as usize + i] = i as i8;
        i += 1;
    }
    let mut i = 0;
    while i < 6 {
        table[b'a' as usize + i] = 10 + i as i8;
        table[b'A' as usize + i] = 10 + i as i8;
        i += 1;
    }
    table
};

/// The value of eight ASCII digits loaded little-endian (first digit in
/// the lowest byte).
#[cfg(feature = "serde")]
#[inline]
fn eight_digits(v: u64) -> u64 {
    let v = v - 0x3030_3030_3030_3030;
    let v = v * 10 + (v >> 8);
    ((v & 0x0000_00ff_0000_00ff).wrapping_mul(100 + (1_000_000 << 32))
        + ((v >> 16) & 0x0000_00ff_0000_00ff).wrapping_mul(1 + (10_000 << 32)))
        >> 32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(text: &str) -> ErrorKind {
        parse(text).unwrap_err().kind()
    }

    #[test]
    fn values_of_every_kind() {
        let v = parse(r#" {"a": [1, -2, 3.5, -0, 1e400, 18446744073709551616], "b": "x\u00e9\n", "c": {}, "d": [], "e": null, "f": true} "#).unwrap();
        assert_eq!(v["a"][0], 1);
        assert_eq!(v["a"][1], -2);
        assert_eq!(v["a"][2], 3.5);
        assert_eq!(v["a"][3].as_number().unwrap().as_str(), Some("-0"));
        assert_eq!(v["a"][4].as_f64(), Some(f64::INFINITY));
        assert_eq!(v["a"][5].as_u64(), None);
        assert_eq!(v["b"], "xé\n");
        assert!(v["c"].as_object().unwrap().is_empty());
        assert!(v["e"].is_null());
        assert_eq!(v["f"], true);
        assert_eq!(
            parse("-9223372036854775808").unwrap().as_i64(),
            Some(i64::MIN)
        );
        assert_eq!(parse("\"\\ud83d\\ude00\"").unwrap(), "😀");
    }

    #[test]
    fn mistakes_have_their_kinds_and_places() {
        assert_eq!(kind(""), ErrorKind::Truncated);
        assert_eq!(kind("[1, 2"), ErrorKind::Truncated);
        assert_eq!(kind("[1, 2,]"), ErrorKind::Syntax);
        assert_eq!(kind("{\"a\":1,}"), ErrorKind::Syntax);
        assert_eq!(kind("{'a':1}"), ErrorKind::Syntax);
        assert_eq!(kind("[1 2]"), ErrorKind::Syntax);
        assert_eq!(kind("tru"), ErrorKind::Truncated);
        assert_eq!(kind("True"), ErrorKind::Syntax);
        assert_eq!(kind("01"), ErrorKind::Number);
        assert_eq!(kind("1."), ErrorKind::Truncated);
        assert_eq!(kind("1.e3"), ErrorKind::Number);
        assert_eq!(kind("+1"), ErrorKind::Number);
        assert_eq!(kind("NaN"), ErrorKind::Number);
        assert_eq!(kind("\"a\tb\""), ErrorKind::String);
        assert_eq!(kind("\"\\x\""), ErrorKind::String);
        assert_eq!(kind("\"\\ud800\""), ErrorKind::String);
        assert_eq!(kind("\"\\udc00\""), ErrorKind::String);
        assert_eq!(kind("{\"a\":1,\"a\":2}"), ErrorKind::DuplicateKey);
        assert_eq!(kind("1 2"), ErrorKind::TrailingData);
        assert_eq!(
            parse_bytes(b"\"\xff\"").unwrap_err().kind(),
            ErrorKind::String
        );
        let e = parse("{\n  \"a\": 1,\n  \"a\": 2\n}").unwrap_err();
        assert_eq!((e.line(), e.column(), e.offset()), (3, 3, 14));
        assert!(
            e.to_string()
                .starts_with("GIONG-E4306: a JSON object has the same key twice"),
            "{e}"
        );
    }

    #[test]
    fn limits() {
        let deep = "[".repeat(129) + &"]".repeat(129);
        assert_eq!(kind(&deep), ErrorKind::TooDeep);
        let ok = "[".repeat(128) + &"]".repeat(128);
        assert!(parse(&ok).is_ok());
        assert!(Options::new().max_depth(200).parse(&deep).is_ok());
        assert_eq!(
            Options::new().max_bytes(3).parse("[1]").unwrap(),
            Value::from(vec![1])
        );
        assert_eq!(
            Options::new().max_bytes(2).parse("[1]").unwrap_err().kind(),
            ErrorKind::TooLarge
        );
        let v = Options::new()
            .allow_duplicate_keys(true)
            .parse(r#"{"a":1,"b":2,"a":3}"#)
            .unwrap();
        assert_eq!(
            v.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(v["a"], 3);
    }

    /// Repeats among the first keys are found as they are read, the others
    /// when the object closes: either way at the repeat, and with
    /// `allow_duplicate_keys` the last value takes the first one's place.
    #[test]
    fn repeated_keys_in_objects_of_every_size() {
        for n in 1..40 {
            for repeat_of in 0..n {
                let mut text = String::from("{");
                for i in 0..n {
                    text += &format!("\"k{i}\":{i},");
                }
                let at = text.len();
                text += &format!("\"k{repeat_of}\":\"last\",\"z\":[{{}}]}}");
                let e = parse(&text).unwrap_err();
                assert_eq!(
                    (e.kind(), e.offset()),
                    (ErrorKind::DuplicateKey, at),
                    "{text}"
                );
                let v = Options::new()
                    .allow_duplicate_keys(true)
                    .parse(&text)
                    .unwrap();
                let m = v.as_object().unwrap();
                assert_eq!(m.len(), n + 1);
                let keys: Vec<String> = (0..n)
                    .map(|i| format!("k{i}"))
                    .chain(["z".to_owned()])
                    .collect();
                assert_eq!(m.keys().cloned().collect::<Vec<_>>(), keys);
                assert_eq!(m[&*format!("k{repeat_of}")], "last");
                for i in (0..n).filter(|&i| i != repeat_of) {
                    assert_eq!(m.get(&format!("k{i}")), Some(&Value::from(i)), "{text}");
                }
                assert_eq!(
                    m.get("z"),
                    Some(&Value::from(vec![Value::Object(Map::new())]))
                );
                assert_eq!(m.get("nope"), None);
            }
        }
        // Several repeats of the same key, past the first keys.
        let text = r#"{"a":0,"b":1,"c":2,"d":3,"e":4,"f":5,"g":6,"h":7,"i":8,"a":9,"j":10,"a":11}"#;
        let v = Options::new()
            .allow_duplicate_keys(true)
            .parse(text)
            .unwrap();
        assert_eq!(v.as_object().unwrap().len(), 10);
        assert_eq!(v["a"], 11);
        assert_eq!(v["j"], 10);
    }

    #[test]
    fn long_strings_scan_past_every_special_byte() {
        for len in 0..40 {
            for special in ["\\n", "\\\"", "é", "\\u0041"] {
                let s = format!("\"{}{special}{}\"", "x".repeat(len), "y".repeat(len % 9));
                let v = parse(&s).unwrap();
                let want: String = serde_json_like(&s);
                assert_eq!(v.as_str().unwrap(), want, "{s}");
            }
        }
    }

    fn serde_json_like(s: &str) -> String {
        s[1..s.len() - 1]
            .replace("\\n", "\n")
            .replace("\\\"", "\"")
            .replace("\\u0041", "A")
    }
}
